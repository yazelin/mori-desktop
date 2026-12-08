//! `FallbackMemoryStore`：遠端優先，連不上就退回本機。
//!
//! 規則：
//!
//! - 線上：讀寫走遠端。遇到「連不到、金鑰不對、裝置沒有權限、伺服器正忙」就轉成離線，
//!   這一次操作改走本機。其他錯誤（例如伺服器回 400、500）是這一次請求本身的
//!   問題，照實回錯，不轉離線。
//! - 離線：全部走本機，不碰網路。[`run_probe_loop`] 每隔一段時間探測一次（失敗就退避），
//!   `/health` 通、`canWrite` 為 true、而且真的讀成功一次索引，才回到線上。
//! - 離線期間寫進本機的內容**不會**自動送回遠端（避免兩份互相覆蓋）。
//! - 校正詞庫（`VoiceDict`）固定走本機：每次聽寫都會讀，不能卡在網路上。
//! - 對話紀錄（[`FallbackMemoryStore::log_turn`]）預設不送；設定打開、在線上、模式帶人設
//!   三個條件都成立才送，離線時不寫。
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
use super::{Memory, MemoryEvent, MemoryIndexEntry, MemoryStore, MemoryType, WriteNote, WriteOutcome};

/// 離線時多久探測一次。
pub const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// 連續探測失敗時，間隔每次加倍，最長到這個值。
pub const PROBE_MAX_INTERVAL: Duration = Duration::from_secs(600);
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
        // 連不上與逾時、中斷對使用者來說是同一件事：服務現在不通
        RemoteError::Unreachable(_) | RemoteError::Interrupted(_) => "unreachable",
        RemoteError::Unauthorized => "unauthorized",
        RemoteError::Forbidden => "forbidden",
        RemoteError::Busy => "busy",
        RemoteError::Rejected { .. } => "rejected",
    }
}

/// 看狀態變化，找出「離線轉上線」的那一下（用來補抓人設）。
#[derive(Debug, Default)]
pub struct RecoveryWatcher {
    was_offline: bool,
}

impl RecoveryWatcher {
    /// 餵入新狀態；只有從離線變成上線那一次回 `true`。
    pub fn observe(&mut self, status: &MemoryLinkStatus) -> bool {
        let recovered = self.was_offline && !status.offline;
        self.was_offline = status.offline;
        recovered
    }
}

/// 把錯誤整理成「固定代碼＋狀態碼」，給 log 與前端用。
/// 不含伺服器回的文字，也不含記憶內容。
pub fn error_code(err: &anyhow::Error) -> (&'static str, Option<u16>) {
    match err.downcast_ref::<RemoteError>() {
        Some(RemoteError::Rejected { status, .. }) => ("rejected", Some(*status)),
        Some(e) => (reason_code(e), None),
        None => ("other", None),
    }
}

/// 探測失敗的退避：30 秒起、每次加倍、最長 10 分鐘，成功後歸零。
#[derive(Debug, Clone)]
pub struct ProbeBackoff {
    base: Duration,
    max: Duration,
    next: Duration,
}

impl ProbeBackoff {
    pub fn new(base: Duration, max: Duration) -> Self {
        Self { base, max: max.max(base), next: base }
    }

    /// 這次探測失敗：回「下次要等多久」，並把再下一次加倍。
    pub fn after_failure(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(self.max);
        wait
    }

    /// 這次探測成功（或本來就在線上）：歸零，回基本間隔。
    pub fn after_success(&mut self) -> Duration {
        self.next = self.base;
        self.base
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
    /// 要不要把對話紀錄送去遠端。預設 `false`。
    log_episodes: bool,
}

impl FallbackMemoryStore {
    /// 一開始當成線上；第一次操作或第一次探測失敗就會轉離線。
    /// 對話紀錄預設不上傳，要用 [`Self::with_log_episodes`] 打開。
    pub fn new(remote: Arc<RemoteMemoryStore>, local: Arc<dyn MemoryStore>) -> Self {
        let (status, _) = watch::channel(MemoryLinkStatus::online());
        Self { remote, local, status, log_episodes: false }
    }

    /// 打開對話紀錄上傳（`memory_remote.log_episodes`）。
    pub fn with_log_episodes(mut self, on: bool) -> Self {
        self.log_episodes = on;
        self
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

    /// 探測一次遠端。回到線上要全部通過：`/health` 回 200、`canWrite` 為 true、
    /// 而且真的讀成功一次索引。不論上次離線的原因是連不上、金鑰不對、正忙或沒有權限，
    /// 都用同一套檢查，免得「健康檢查通、記憶端點不通」時在線上、離線之間來回。
    /// 成功回 `true`；失敗回 `false`（狀態標成離線，或維持原狀）。
    /// 只確認連得上，不會把本機的內容送出去。
    pub async fn probe(&self) -> bool {
        let health = match self.remote.health().await {
            Ok(h) => h,
            Err(e) => {
                self.set_status(MemoryLinkStatus::offline(reason_code(&e)));
                return false;
            }
        };
        if !health.can_write {
            self.set_status(MemoryLinkStatus::offline("forbidden"));
            return false;
        }
        match self.remote.read_index().await {
            Ok(_) => {
                self.set_status(MemoryLinkStatus::online());
                true
            }
            Err(err) => {
                // 屬於「用不了遠端」的錯誤就標成離線；其他（例如 500）不改變狀態，
                // 但也不算恢復。
                if let Some(e) = err.downcast_ref::<RemoteError>().filter(|e| e.means_offline()) {
                    self.set_status(MemoryLinkStatus::offline(reason_code(e)));
                }
                false
            }
        }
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

    /// 把這一輪對話記成一筆紀錄。三個條件都成立才送，缺一不送：
    /// 1. 設定開了 `memory_remote.log_episodes`（預設關）；
    /// 2. 遠端在線上（離線時不寫，也不存本機）；
    /// 3. 這個模式帶人設（`include_persona`）。
    ///
    /// 使用者與回覆各截 [`EPISODE_SIDE_CHARS`] 個字。回傳有沒有送成功。
    pub async fn log_turn(&self, include_persona: bool, user: &str, reply: &str) -> bool {
        if !self.log_episodes || !include_persona || !self.is_online() {
            return false;
        }
        match self.remote.log_episode(&format_episode(user, reply)).await {
            Ok(()) => true,
            Err(e) => {
                if e.means_offline() {
                    self.set_status(MemoryLinkStatus::offline(reason_code(&e)));
                }
                false
            }
        }
    }

    /// agent 回合前要放進提示詞的記憶索引。遠端出錯（含 `Rejected`）時不靜默變成
    /// 空索引：記一行 warn（只有固定代碼與狀態碼）並退回本機索引。
    pub async fn read_index_context_for_agent(&self) -> String {
        match self.read_index_as_context().await {
            Ok(s) => s,
            Err(e) => {
                let (code, status) = error_code(&e);
                tracing::warn!(code, status = ?status, "記憶索引讀取失敗，這一輪改用本機索引");
                self.local.read_index_as_context().await.unwrap_or_default()
            }
        }
    }
}

/// 啟動時先探測一次，之後離線時每隔一段時間再探測。連續失敗就退避：
/// 從 `base` 起、每次加倍、最長 `max`，成功後歸零。`store` 被放掉後自己結束。
pub async fn run_probe_loop(store: Weak<FallbackMemoryStore>, base: Duration, max: Duration) {
    run_probe_loop_with(store, base, max, tokio::time::sleep).await
}

/// 同 [`run_probe_loop`]，睡眠由呼叫端注入（測試用，不用真的等）。
pub async fn run_probe_loop_with<S, Fut>(
    store: Weak<FallbackMemoryStore>,
    base: Duration,
    max: Duration,
    mut sleep: S,
) where
    S: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut backoff = ProbeBackoff::new(base, max);
    let mut first = true;
    loop {
        let wait = {
            let Some(s) = store.upgrade() else { return };
            if first || !s.is_online() {
                if s.probe().await { backoff.after_success() } else { backoff.after_failure() }
            } else {
                backoff.after_success()
            }
        };
        first = false;
        sleep(wait).await;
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
        // 搜尋結果裡的對話紀錄（episode-…）：伺服器沒有單筆讀取的端點，內容只在搜尋結果裡
        if id.starts_with("episode-") {
            return Err(anyhow::anyhow!("對話紀錄（{id}）只供參考，不能開啟；內容已在搜尋結果裡"));
        }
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
        self.write_with_outcome(memory).await.map(|_| ())
    }

    /// 遠端優先；遠端寫不進去（連不上、中斷、金鑰、權限、正忙）就存本機。
    /// 存本機時 `fact-`、`entity-` 開頭的 id 要改成本機自己的名字（`local-…`）：
    /// 沿用遠端的 id，恢復上線後會被遠端遮住、永遠讀不到。
    async fn write_with_outcome(&self, mut memory: Memory) -> Result<WriteOutcome> {
        let wants_remote = memory.memory_type != MemoryType::VoiceDict;
        if wants_remote && self.is_online() {
            match self.remote.write_with_outcome(memory.clone()).await {
                Ok(o) => return Ok(o),
                Err(e) => {
                    if let Some(e) = self.absorb(e) {
                        return Err(e);
                    }
                }
            }
        }
        let mut outcome = WriteOutcome::default();
        // 本機的名字一律加 `local-` 前綴：`fact-`／`entity-` 開頭的沿用會被遠端遮住；
        // 新記憶的 slug 名字則要跟之後遠端的 id 分得開。已經存在的本機檔（編輯舊的本機記憶）
        // 與已經是 `local-` 開頭的維持原名，不另外複製一份。
        if wants_remote && !memory.id.starts_with("local-") {
            let exists_locally = !is_remote_id(&memory.id)
                && self.local.read(&memory.id).await.ok().flatten().is_some();
            if !exists_locally {
                memory.id = format!("local-{}", memory.id);
                outcome.new_id = Some(memory.id.clone());
            }
        }
        if wants_remote {
            outcome.note = Some(WriteNote::SavedLocally);
        }
        self.local.write(memory).await?;
        Ok(outcome)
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
        setup_with_log_episodes(server, false)
    }

    fn setup_with_log_episodes(
        server: &MockServer,
        log_episodes: bool,
    ) -> (Arc<FallbackMemoryStore>, Arc<LocalMarkdownMemoryStore>, TempDir) {
        let dir = tempdir().unwrap();
        let local = Arc::new(LocalMarkdownMemoryStore::new(dir.path().to_path_buf()).unwrap());
        let remote = Arc::new(
            RemoteMemoryStore::new(RemoteMemoryConfig {
                endpoint: server.uri(),
                token: "test-token-not-real".into(),
                timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(5),
            })
            .unwrap(),
        );
        let store = Arc::new(FallbackMemoryStore::new(remote, local.clone()).with_log_episodes(log_episodes));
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
                read_timeout: Duration::from_secs(2),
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
        assert_eq!(local.read("local-m1").await.unwrap().unwrap().body, "不吃香菜");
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
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;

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
        assert!(local.read("local-m1").await.unwrap().is_some());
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
        let (store, local, _dir) = setup_with_log_episodes(&server, true);

        assert!(store.log_turn(true, "一段虛構的問題", "一段虛構的回應").await);
        assert_eq!(count(&server, "/episode").await, 1);

        store.read_index().await.unwrap(); // 401 → 離線
        assert!(store.status().offline);
        assert!(!store.log_turn(true, "離線時的問題", "離線時的回應").await);
        assert_eq!(count(&server, "/episode").await, 1);
        // 對話紀錄從不寫本機
        assert!(local.read_index().await.unwrap().is_empty());
    }

    /// 對話紀錄上傳：預設不送；「開關打開」「線上」「該模式帶人設」三個條件缺一不送。
    #[tokio::test]
    async fn episode_needs_all_three_conditions() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/episode", 200, json!({ "episodeId": "p1" })).await;
        mount(&server, "POST", "/recall", 401, json!({ "error": "金鑰不對" })).await;

        // 預設（開關沒開）：就算線上、模式帶人設也不送
        let (store, _l, _d) = setup(&server);
        assert!(!store.log_turn(true, "問", "答").await);
        assert_eq!(count(&server, "/episode").await, 0);

        // 開關開了但模式沒帶人設：不送
        let (store, _l, _d) = setup_with_log_episodes(&server, true);
        assert!(!store.log_turn(false, "問", "答").await);
        assert_eq!(count(&server, "/episode").await, 0);

        // 開關開了、模式有人設、但離線：不送
        store.read_index().await.unwrap();
        assert!(store.status().offline);
        assert!(!store.log_turn(true, "問", "答").await);
        assert_eq!(count(&server, "/episode").await, 0);

        // 三個都滿足：送，內容是格式化後的一筆
        let (store, _l, _d) = setup_with_log_episodes(&server, true);
        assert!(store.log_turn(true, "問", "答").await);
        assert_eq!(count(&server, "/episode").await, 1);
        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs.iter().find(|r| r.url.path() == "/episode").unwrap().body).unwrap();
        assert_eq!(body, json!({ "body": "使用者：問\nMori：答" }));
    }

    /// 恢復上線前要真的讀成功一次：`/health` 通了、記憶端點還是不行時，
    /// 狀態不會來回切換（只有第一次轉離線發一次事件）。
    #[tokio::test]
    async fn probe_does_not_flap_when_health_ok_but_memory_fails() {
        for (status, reason) in [(401u16, "unauthorized"), (503, "busy"), (403, "forbidden")] {
            let server = MockServer::start().await;
            mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
            mount(&server, "POST", "/recall", status, json!({ "error": "x" })).await;
            let (store, _local, _dir) = setup(&server);
            let mut rx = store.subscribe();

            store.read_index().await.unwrap(); // 轉離線，發一次事件
            assert!(rx.has_changed().unwrap());
            assert_eq!(rx.borrow_and_update().reason.as_deref(), Some(reason));

            for _ in 0..3 {
                assert!(!store.probe().await, "{status}");
            }
            assert!(!rx.has_changed().unwrap(), "{status}: 探測不該再發狀態事件");
            assert!(store.status().offline);
            assert_eq!(store.status().reason.as_deref(), Some(reason));
        }
    }

    #[tokio::test]
    async fn probe_needs_can_write_and_a_successful_read() {
        let server = MockServer::start().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": false })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        let (store, _local, _dir) = setup(&server);
        store.read_index().await.unwrap();
        // 不是離線狀態也一樣：canWrite 為 false 不算恢復（原本就在線上時，探測會把它標成離線）
        assert!(!store.probe().await);
        assert!(store.status().offline);
        assert_eq!(store.status().reason.as_deref(), Some("forbidden"));

        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        assert!(store.probe().await);
        assert!(!store.status().offline);
        assert_eq!(count(&server, "/recall").await, 1, "恢復前讀過一次索引");
    }

    // ── remember／forget／搜尋與遠端的銜接 ────────────────────────

    async fn run_skill<S: crate::skill::Skill>(skill: S, args: serde_json::Value) -> anyhow::Result<crate::skill::SkillOutput> {
        skill.execute(args, &crate::context::Context::default()).await
    }

    fn remember_args(title: &str, content: &str) -> serde_json::Value {
        json!({ "title": title, "content": content, "category": "preference" })
    }

    /// 線上 remember 回給 LLM 的是伺服器的 fact- id；接著用它 edit、forget 都打到遠端。
    #[tokio::test]
    async fn remember_online_returns_fact_id_and_edit_forget_hit_remote() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 200, json!({ "factId": "f1", "sameKindActive": [] })).await;
        mount_fact_read(&server, "f1", "不吃香菜").await;
        mount(&server, "POST", "/invalidate", 200, json!({ "ok": true })).await;
        let (store, local, _dir) = setup(&server);

        let out = run_skill(crate::skill::RememberSkill::new(store.clone()), remember_args("口味", "不吃香菜")).await.unwrap();
        let id = out.data.as_ref().unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(id, "fact-f1");
        assert!(local.read_index().await.unwrap().is_empty());

        let edited = edit(&store, &id, "不吃香菜也不吃蔥").await.unwrap();
        assert!(edited.user_message.contains("更新"), "{}", edited.user_message);
        let bodies = remember_bodies(&server.received_requests().await.unwrap());
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[1]["supersedes"], json!(["f1"]));

        run_skill(crate::skill::ForgetMemorySkill::new(store.clone()), json!({ "id": id })).await.unwrap();
        assert_eq!(count(&server, "/invalidate").await, 1);
        let reqs = server.received_requests().await.unwrap();
        let inv: serde_json::Value = serde_json::from_slice(&reqs.iter().find(|r| r.url.path() == "/invalidate").unwrap().body).unwrap();
        assert_eq!(inv, json!({ "factId": "f1" }));
    }

    /// 離線 remember：存本機、檔名加 local-、回覆註明；恢復上線後用該 id 讀得到。
    #[tokio::test]
    async fn remember_offline_saves_local_prefixed_file_and_says_so() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 503, json!({ "error": "忙" })).await;
        let (store, local, _dir) = setup(&server);

        let out = run_skill(crate::skill::RememberSkill::new(store.clone()), remember_args("口味", "不吃香菜")).await.unwrap();
        assert!(out.user_message.contains("遠端暫時寫不進去，已先存在本機"), "{}", out.user_message);
        assert!(!out.user_message.contains("我記下了"));
        let id = out.data.as_ref().unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(id, "local-口味");
        assert_eq!(local.read(&id).await.unwrap().unwrap().body, "不吃香菜");
        assert!(local.read("口味").await.unwrap().is_none());

        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        assert!(store.probe().await);
        assert_eq!(store.read(&id).await.unwrap().unwrap().body, "不吃香菜");
    }

    /// 編輯一筆本來就在本機的舊記憶（離線）：維持原檔名，不另外複製一份 local-。
    #[tokio::test]
    async fn offline_edit_of_existing_local_memory_keeps_its_name() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 503, json!({ "error": "忙" })).await;
        let (store, local, _dir) = setup(&server);
        local.write(memory("old_note", "舊筆記", "舊內容", MemoryType::Preference)).await.unwrap();
        store.write(memory("old_note", "舊筆記", "改過", MemoryType::Preference)).await.unwrap();
        assert_eq!(local.read("old_note").await.unwrap().unwrap().body, "改過");
        assert!(local.read("local-old_note").await.unwrap().is_none());
    }

    /// 已失效的事實：給 LLM 的內容標明已失效；edit 不帶 supersedes、另存新的一筆並註明。
    #[tokio::test]
    async fn expired_fact_is_marked_and_edit_saves_a_new_one() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/entity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "fact": { "id": "f1", "subjectId": "e1", "subjectName": "測試者", "predicate": "口味",
                          "object": "愛吃香菜", "validFrom": "2026-01-02", "validTo": "2026-06-01" }
            })))
            .mount(&server)
            .await;
        mount(&server, "POST", "/remember", 200, json!({ "factId": "f9", "sameKindActive": [] })).await;
        let (store, _local, _dir) = setup(&server);

        let m = store.read("fact-f1").await.unwrap().unwrap();
        assert!(m.body.contains("已失效") && m.description.contains("已失效"), "{m:?}");
        let recalled = run_skill(crate::skill::RecallMemorySkill::new(store.clone()), json!({ "id": "fact-f1" })).await.unwrap();
        assert!(recalled.user_message.contains("已失效"));

        let out = edit(&store, "fact-f1", "改成不吃香菜").await.unwrap();
        assert!(out.user_message.contains("已失效") && out.user_message.contains("另存為新的一筆"), "{}", out.user_message);
        assert_eq!(out.data.as_ref().unwrap()["id"], "fact-f9");
        let bodies = remember_bodies(&server.received_requests().await.unwrap());
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].get("supersedes").is_none());
        assert_eq!(bodies[0]["objectText"], "改成不吃香菜", "新內容不帶失效標記");
    }

    /// 搜尋結果裡的對話紀錄：標明只供參考；用它的 id 讀取給清楚的錯誤，不打網路、不落到本機找不到。
    #[tokio::test]
    async fn episode_hits_are_marked_and_not_openable() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/search", 200, json!({ "hits": [
            { "kind": "episode", "id": "p1", "text": "使用者：你好" },
            { "kind": "fact", "id": "f1", "text": "不吃香菜", "name": "口味" }
        ] })).await;
        let (store, _local, _dir) = setup(&server);

        let hits = store.search("你好", 5).await.unwrap();
        assert_eq!(hits[0].id, "episode-p1");
        assert!(hits[0].body.contains("只供參考，不可開啟") && hits[0].description.contains("只供參考"), "{:?}", hits[0]);
        assert!(!hits[1].body.contains("只供參考"));

        let err = store.read("episode-p1").await.unwrap_err();
        assert!(format!("{err}").contains("只供參考"), "{err}");
        assert_eq!(count(&server, "/entity").await, 0);
    }

    /// 伺服器回的 sameKindActive 帶回給 LLM（不含剛寫的那筆）。
    #[tokio::test]
    async fn same_kind_active_is_passed_back_to_the_llm() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/remember", 200, json!({
            "factId": "f2",
            "sameKindActive": [
                { "factId": "f0", "object": "舊的口味" },
                { "factId": "f2", "object": "剛寫的" }
            ]
        })).await;
        let (store, _local, _dir) = setup(&server);
        let out = run_skill(crate::skill::RememberSkill::new(store.clone()), remember_args("口味", "新的口味")).await.unwrap();
        assert!(out.user_message.contains("同類仍有效的事實：fact-f0（舊的口味）"), "{}", out.user_message);
        assert!(out.user_message.contains("要取代請用 edit"));
        assert!(!out.user_message.contains("剛寫的"), "不列出剛寫的那筆");
        assert_eq!(out.data.as_ref().unwrap()["id"], "fact-f2");

        // 沒有同類事實就不多說
        let server2 = MockServer::start().await;
        mount(&server2, "POST", "/remember", 200, json!({ "factId": "f3", "sameKindActive": [] })).await;
        let (store2, _l, _d) = setup(&server2);
        let out = run_skill(crate::skill::RememberSkill::new(store2), remember_args("口味", "x")).await.unwrap();
        assert!(!out.user_message.contains("同類"));
    }

    #[test]
    fn recovery_watcher_fires_only_on_offline_to_online() {
        let mut w = RecoveryWatcher::default();
        assert!(!w.observe(&MemoryLinkStatus::online()), "一開始就在線上不算恢復");
        assert!(!w.observe(&MemoryLinkStatus::offline("busy")));
        assert!(!w.observe(&MemoryLinkStatus::offline("unreachable")), "離線換原因不算恢復");
        assert!(w.observe(&MemoryLinkStatus::online()));
        assert!(!w.observe(&MemoryLinkStatus::online()));
        assert!(!w.observe(&MemoryLinkStatus::offline("busy")));
        assert!(w.observe(&MemoryLinkStatus::online()));
    }

    #[test]
    fn probe_backoff_doubles_up_to_cap_and_resets() {
        let mut b = ProbeBackoff::new(Duration::from_secs(30), Duration::from_secs(600));
        let waits: Vec<u64> = (0..7).map(|_| b.after_failure().as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 600, 600]);
        assert_eq!(b.after_success().as_secs(), 30);
        assert_eq!(b.after_failure().as_secs(), 30);
    }

    /// agent 回合前讀索引：遠端回 Rejected（例如 500）時不要靜默變空，退回本機索引。
    #[tokio::test]
    async fn agent_index_falls_back_to_local_on_rejected() {
        let server = MockServer::start().await;
        mount(&server, "POST", "/recall", 500, json!({ "error": "記憶服務出錯" })).await;
        let (store, local, _dir) = setup(&server);
        local.write(memory("m1", "本機筆記", "內容甲", MemoryType::Preference)).await.unwrap();

        let ctx = store.read_index_context_for_agent().await;
        assert!(ctx.contains("本機筆記"), "{ctx}");
        assert!(!store.status().offline, "Rejected 不算離線");
    }

    #[test]
    fn error_code_has_no_server_text() {
        let e: anyhow::Error = RemoteError::Rejected { status: 500, message: "記憶服務出錯" }.into();
        assert_eq!(error_code(&e), ("rejected", Some(500)));
        let e: anyhow::Error = RemoteError::Unauthorized.into();
        assert_eq!(error_code(&e), ("unauthorized", None));
        assert_eq!(error_code(&anyhow::anyhow!("whatever")), ("other", None));
    }

    // ── 編輯記憶（edit_memory 走 read → write）────────────────────

    async fn mount_fact_read(server: &MockServer, id: &str, object: &str) {
        Mock::given(method("POST"))
            .and(path("/entity"))
            .and(wiremock::matchers::body_partial_json(json!({ "factId": id })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "fact": { "id": id, "subjectId": "e1", "subjectName": "測試者", "predicate": "口味",
                          "object": object, "validFrom": "2026-01-02", "validTo": null }
            })))
            .mount(server)
            .await;
    }

    async fn edit(store: &Arc<FallbackMemoryStore>, id: &str, content: &str) -> anyhow::Result<crate::skill::SkillOutput> {
        use crate::skill::Skill;
        let skill = crate::skill::EditMemorySkill::new(store.clone());
        skill
            .execute(json!({ "id": id, "new_content": content }), &crate::context::Context::default())
            .await
    }

    fn remember_bodies(reqs: &[wiremock::Request]) -> Vec<serde_json::Value> {
        reqs.iter()
            .filter(|r| r.url.path() == "/remember")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    /// supersedes 遇到 404（舊的已被作廢或不存在）：改以不帶 supersedes 的新事實重送，
    /// 使用者的修改不會憑空消失；回傳新 id，接著再改一次也成功。
    #[tokio::test]
    async fn edit_with_missing_superseded_fact_resends_as_new_fact() {
        let server = MockServer::start().await;
        mount_fact_read(&server, "f1", "舊內容").await;
        mount_fact_read(&server, "f2", "新內容一").await;
        // 帶 supersedes: f1 的請求一律 404；其餘成功
        Mock::given(method("POST"))
            .and(path("/remember"))
            .and(wiremock::matchers::body_partial_json(json!({ "supersedes": ["f1"] })))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "找不到這筆事實" })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "factId": "f2", "sameKindActive": [] })))
            .mount(&server)
            .await;
        let (store, local, _dir) = setup(&server);

        let out = edit(&store, "fact-f1", "新內容一").await.unwrap();
        assert!(out.user_message.contains("原記憶已被更新或不存在，已另存為新的一筆"), "{}", out.user_message);
        assert_eq!(out.data.as_ref().unwrap()["id"], "fact-f2", "回傳新的 id");
        let bodies = remember_bodies(&server.received_requests().await.unwrap());
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["supersedes"], json!(["f1"]));
        assert!(bodies[1].get("supersedes").is_none());
        assert_eq!(bodies[1]["objectText"], "新內容一", "新內容有存下來");
        assert!(local.read_index().await.unwrap().is_empty());
        assert!(!store.status().offline, "404 不算離線");

        // 用回傳的新 id 再改一次：這次 supersedes: f2 成功，不再 404
        let out2 = edit(&store, "fact-f2", "新內容二").await.unwrap();
        assert!(!out2.user_message.contains("另存為新的一筆"), "{}", out2.user_message);
        assert_eq!(out2.data.as_ref().unwrap()["id"], "fact-f2");
        let bodies = remember_bodies(&server.received_requests().await.unwrap());
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[2]["supersedes"], json!(["f2"]));
    }

    #[tokio::test]
    async fn edit_error_says_the_superseded_memory_was_not_found_when_resend_fails() {
        let server = MockServer::start().await;
        mount_fact_read(&server, "f1", "舊內容").await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "找不到這筆事實" })))
            .mount(&server)
            .await;
        let (store, _local, _dir) = setup(&server);
        let err = edit(&store, "fact-f1", "新內容").await.unwrap_err();
        let shown = format!("{err:#}");
        assert!(shown.contains("要取代的那筆記憶找不到"), "{shown}");
    }

    /// 遠端暫時寫不進去退回本機時，本機檔名不能沿用 `fact-<id>`
    /// （恢復上線後 fact- 開頭的 id 會走遠端，本機那份會被遮住讀不到）。
    #[tokio::test]
    async fn edit_falling_back_to_local_uses_local_name_and_says_so() {
        let server = MockServer::start().await;
        mount_fact_read(&server, "f1", "舊內容").await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({ "error": "忙" })))
            .mount(&server)
            .await;
        let (store, local, _dir) = setup(&server);

        let out = edit(&store, "fact-f1", "新內容").await.unwrap();
        assert!(out.user_message.contains("遠端暫時寫不進去，已先存在本機"), "{}", out.user_message);
        let new_id = out.data.as_ref().unwrap()["id"].as_str().unwrap().to_string();
        assert!(!new_id.starts_with("fact-") && !new_id.starts_with("entity-"), "{new_id}");
        assert_eq!(local.read(&new_id).await.unwrap().unwrap().body, "新內容");
        assert!(local.read("fact-f1").await.unwrap().is_none());
        assert!(store.status().offline);
        // 恢復上線（探測成功）之後，用這個 id 仍然讀得到：它不是 fact-／entity- 開頭，
        // 一律走本機，不被遠端遮住
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        assert!(store.probe().await);
        assert!(!store.status().offline, "已經回到線上");
        assert_eq!(store.read(&new_id).await.unwrap().unwrap().body, "新內容");
        // 對照：沿用 fact- 名字的話，線上時會被遠端接走、本機那份讀不到
        assert!(is_remote_id("fact-f1") && !is_remote_id(&new_id));
    }

    /// entity- 開頭的 id：伺服器沒有「取代整個人物」的說法，編輯只會新增一筆事實，
    /// 不帶 supersedes；回覆要講清楚。
    #[tokio::test]
    async fn edit_entity_id_adds_new_fact_and_says_old_remains() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/entity"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "entity": { "id": "e9", "type": "person", "name": "某人", "summary": "摘要" },
                "aliases": [], "activeFacts": [], "pastFacts": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/remember"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "factId": "f7", "sameKindActive": [] })))
            .mount(&server)
            .await;
        let (store, _local, _dir) = setup(&server);
        let out = edit(&store, "entity-e9", "補充").await.unwrap();
        assert!(out.user_message.contains("這類編輯會新增一筆，舊的仍在"), "{}", out.user_message);
        let bodies = remember_bodies(&server.received_requests().await.unwrap());
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].get("supersedes").is_none());
    }

    /// 探測迴圈的退避：用可注入的睡眠（只記錄時間、不真的等）驗 30 秒起、加倍、
    /// 上限 10 分鐘，成功後歸零。
    #[tokio::test]
    async fn probe_loop_backoff_schedule_with_injected_sleep() {
        let server = MockServer::start().await;
        mount(&server, "GET", "/health", 503, json!({ "error": "忙" })).await;
        let (store, _local, _dir) = setup(&server);
        let slept = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let rec = slept.clone();
        let handle = tokio::spawn(run_probe_loop_with(
            Arc::downgrade(&store),
            Duration::from_secs(30),
            Duration::from_secs(600),
            move |d: Duration| {
                let rec = rec.clone();
                async move {
                    rec.lock().unwrap().push(d.as_secs());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            },
        ));
        let wait_len = |n: usize| {
            let slept = slept.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while slept.lock().unwrap().len() < n {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
        };
        wait_len(7).await;
        assert_eq!(slept.lock().unwrap()[..7], [30, 60, 120, 240, 480, 600, 600]);

        // 伺服器恢復：成功後歸零，之後在線上一律睡基本間隔 30 秒
        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        wait_len(12).await;
        handle.abort();
        let all = slept.lock().unwrap().clone();
        let first_reset = all[7..].iter().position(|&x| x == 30).expect("成功後歸零") + 7;
        assert!(all[first_reset..].iter().all(|&x| x == 30), "{all:?}");
        assert!(all[7..first_reset].iter().all(|&x| x == 600), "{all:?}");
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
        let handle = tokio::spawn(run_probe_loop(
            Arc::downgrade(&store),
            Duration::from_millis(50),
            Duration::from_millis(200),
        ));

        // 一開始就探測一次：連不上 → 離線
        let mut rx = store.subscribe();
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.offline)).await.unwrap().unwrap();

        server.reset().await;
        mount(&server, "GET", "/health", 200, json!({ "ok": true, "device": "test-laptop", "canWrite": true })).await;
        mount(&server, "POST", "/recall", 200, json!({ "facts": [], "episodes": [], "text": "" })).await;
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| !s.offline)).await.unwrap().unwrap();

        // store 放掉後迴圈自己結束
        drop(rx);
        drop(store);
        tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
    }
}
