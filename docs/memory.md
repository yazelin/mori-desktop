# Memory System

Mori 的記憶機制設計。三層分離 + Markdown 為底 + Tool-First。

## 設計原則

1. **Markdown 是儲存單位,不是 vector DB** — LLM 對檔案系統熟,可審計、可同步、效能不夠再加速
2. **跟 Claude Code auto-memory 同款結構** — 已驗證有用、Letta 研究背書
3. **三層分離對應不同生命週期** — Core(常駐)/ Working(會話)/ Archival(長期)
4. **Cross-device 從 day 1 預留** — phase 7+ 加 SyncedMemoryStore 不重寫

## 三層

### Core Memory(永遠在 LLM context)

```
~/.mori/MEMORY.md
```

格式:索引 + 短描述,~2KB 上限。每次對話都灌進 system prompt。

```markdown
- [User identity](user_identity.md) — 林亞澤,繁中為主,軟體開發者
- [Active task](active_task.md) — 在做 mori-desktop phase 1
- [Recent skills](recent_skills.md) — 上次 EchoSkill 結果
```

對應 Claude Code 的 `MEMORY.md` 索引檔。Mori 寫的時候會自己維護這個檔的精簡。

### Working Memory(本次 session)

```
~/.mori/sessions/<timestamp>/
├── conversation.jsonl       逐輪對話 (role + content + timestamp)
├── skill_calls.jsonl        每次 tool call + 結果
└── context_snapshots/        每次抓的 Context bundle
```

Session 結束(關閉 Mori 或長時間閒置)→ LLM 對 session 寫摘要 → 摘要進 archival,raw session 保留 N 天後刪除。

### Archival Memory(長期可搜尋)

```
~/.mori/memory/                        ← 跟 Claude Code auto-memory 同款
├── MEMORY.md                          ← 全索引(每行一個 memory)
├── user_preferences.md                ← frontmatter: type=preference
├── skill_history_translate.md         ← frontmatter: type=skill_outcome
├── project_mori_desktop.md            ← frontmatter: type=project
├── reference_groq_quirks.md           ← frontmatter: type=reference
└── ...
```

每個 memory 檔的格式:

```markdown
---
name: User prefers terse responses
description: Established 2026-05-06; user explicitly asked for shorter style
type: preference
created: 2026-05-06T14:23
last_used: 2026-05-07T09:15
---

User prefers responses without:
- Unnecessary preamble
- Repeating what they just said
- Step-by-step explanations they didn't ask for
```

搜尋方式(由簡入繁,看效果決定):

| Phase | 機制 |
|---|---|
| 1E | **目前實作**:system prompt 只送索引(`read_index_as_context`),LLM 看到後自行判斷需要哪幾筆 → 呼叫 `recall_memory(id)` skill 拉 body(multi-turn tool call)|
| 5+ | 加 `sqlite-vec` embedding 加速,大量記憶時 LLM 透過 `search_memory(query)` skill 走語意搜尋 |
| 7+ | 跨裝置 CRDT 合併 |
| 9+ | 自動分類 / 自動失效(`stale` 標記) |

## 對應的 Trait

```rust
// crates/mori-core/src/memory/mod.rs

pub struct Memory {
    pub id: String,             // 檔名(不含 .md)
    pub name: String,
    pub description: String,
    pub memory_type: MemoryType,
    pub created: DateTime<Utc>,
    pub last_used: DateTime<Utc>,
    pub body: String,           // markdown content
}

pub enum MemoryType {
    UserIdentity,
    Preference,
    SkillOutcome,
    Project,
    Reference,
    VoiceDict,         // 5E-3: VoiceInput cleanup 校正詞庫
    Other(String),
}

#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// 讀完整索引(MEMORY.md)
    async fn read_index(&self) -> Result<Vec<MemoryIndexEntry>>;

    /// 讀單一 memory
    async fn read(&self, id: &str) -> Result<Option<Memory>>;

    /// 寫入 / 更新
    async fn write(&self, memory: Memory) -> Result<()>;

    /// 搜尋(phase 1-4: grep + LLM 判斷;phase 5+: vec)
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Memory>>;

    /// 刪除
    async fn delete(&self, id: &str) -> Result<()>;

    /// 訂閱事件流(寫入 / 更新 / 刪除)
    fn observe(&self) -> BoxStream<'static, MemoryEvent>;

    /// 5E-3: 按 type 列出 memory(逐檔讀 frontmatter 過濾)
    async fn list_by_types(&self, types: &[MemoryType]) -> Result<Vec<Memory>>;
}
```

## Memory type 一覽

| type | 寫入 | 讀取 | 用途 |
|---|---|---|---|
| `user_identity` | Agent | Core index | 「我是誰」`遲名 / 角色 / 偏好風格` |
| `preference` | Agent | Core index | 「我喜歡」`簡潔回應 / 不要 emoji` 之類個人偏好 |
| `skill_outcome` | Agent(自動) | Core index | Skill 執行結果(translate / polish 後續可 recall) |
| `project` | Agent | Core index | 進行中的專案脈絡 |
| `reference` | Agent | Core index | 外部 link / Slack channel / Linear project 等 |
| **`voice_dict`** | Agent | **VoiceInput inject_memory_types** | **5E-3:校正詞庫** — Whisper 容易翻錯的人名 / 公司名 / 專有名詞 / 個人慣用語。Voice profile 設 `inject_memory_types: [voice_dict]` 後拼進 cleanup LLM system prompt |
| `Other(X)` | Agent | 自訂用途 | 你自己想分 type 都行 |

### voice_dict 範例

```markdown
---
name: STT 校正詞庫
description: 人名 / 公司名 / 專有名詞 Whisper 容易翻錯的清單
type: voice_dict
created: 2026-05-12T22:00:00Z
last_used: 2026-05-12T22:00:00Z
---

- **Annuli**:Mori 的長期記憶 repo 名,Whisper 容易翻成「安奴利」/「安列利」
- **world-tree**:不要翻成「世界樹」,英文保留
- **智凱**:同事人名,Whisper 常翻成「植凱」/「致凱」
- 「也就是」是我慣用語,不要被改成「就是」
```

要啟用:
1. **Agent 模式**(`Ctrl+Alt+Space`)講「幫我記一個 voice_dict:Annuli 不要翻成安奴利」→ Mori `remember` skill 寫到 `~/.mori/memory/`
2. **Voice profile** 加 `inject_memory_types: [voice_dict]`(或全域 `config.json` `voice_input.inject_memory_types: ["voice_dict"]`)
3. 下次 `Ctrl+Alt+Space` 講話時 cleanup LLM 會看到這份詞庫,校正時參考

## Phase 1 實作:`LocalMarkdownMemoryStore`

```rust
// crates/mori-core/src/memory/markdown.rs

pub struct LocalMarkdownMemoryStore {
    root: PathBuf,                        // ~/.mori/memory/
}

impl LocalMarkdownMemoryStore {
    pub fn new(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root)?;
        let index = root.join("MEMORY.md");
        if !index.exists() {
            std::fs::write(&index, "# Mori Memory Index\n\n")?;
        }
        Ok(Self { root })
    }
}
```

目前實作:`LocalMarkdownMemoryStore`(`crates/mori-core/src/memory/markdown.rs`)
全套 read / write / search / delete / observe 都已落地。grep + LLM 判斷的搜尋
路徑已 ship,vector embedding 等下階段才上(見 phase 表)。

## 跨裝置(Phase 7+ 願景)

```rust
// crates/mori-core/src/memory/synced.rs

pub struct SyncedMemoryStore<L: MemoryStore, R: MemoryStore> {
    local: L,
    remote: R,
    crdt: Arc<RwLock<yrs::Doc>>,
}
```

每個 memory 檔的 frontmatter 加:
```yaml
last_modified: 2026-05-07T14:23:00Z
device_id: acer-sf14-73
content_hash: sha256:...
```

衝突解決:雙方都改了同一個檔 → CRDT 自動合併;若 CRDT 也合不出來(語意衝突)→ 拉 LLM 看兩版,merge 成第三版。

## 跟 Annuli 的關係(Phase 9+)

Annuli 已有更成熟的記憶結構(persona / users / rings / knowledge / drafts)。等 Annuli 加上 MCP server 後,Mori 多一個實作:

```rust
pub struct AnnuliMcpMemoryStore {
    mcp_client: McpClient,
}
```

把 `read` / `write` / `search` 都轉成 MCP tool calls 給 Annuli 處理。Mori 變成 Annuli 的客戶端,共用同一個靈魂。

目前不接 Annuli,先用 LocalMarkdown 建立信心,等 Annuli 那邊穩定再切換。

## 遠端記憶服務（`memory_remote`）

`~/.mori/config.json` 的 `memory_remote` 可以把長期記憶接到你自己架的記憶服務（設定範例見 `config.example.json`）。選用順序：遠端記憶 → annuli（要自己在設定裡啟用）→ 本機 Markdown。連不上、金鑰不對、裝置沒有對應的說話者、伺服器正忙時退回本機，畫面顯示「長期記憶離線」；離線期間寫進本機的內容不會自動送回遠端。

- 逾時：讀取預設 3 秒（`read_timeout_secs`）、寫入預設 10 秒（`timeout_secs`）。
- 寫入只在「確定沒送出」（連線建立失敗、伺服器回 503）時重試一次；逾時或送出後中斷不重試，避免同一筆寫兩次。
- 恢復上線前要 `/health` 通、`canWrite` 為 true、而且真的讀成功一次索引；連續失敗用退避（30 秒起、每次加倍、最長 10 分鐘）。
- 人設（`SOUL.md`、`USER.md`）啟動時與恢復上線時從服務抓，存成 `~/.mori/cache/persona/persona.json`；`memory_remote` 沒啟用就不看快取，只用本機 vault。
- 對話紀錄預設**不上傳**。`log_episodes: true` 之後，帶人設的對話模式每一輪會把逐字稿與回應（各最多 2000 字）上傳，只在線上時送。逐字稿可能含你選取的文字或剪貼簿內容。

`remember`、`forget` 與遠端：

- 線上 `remember` 回給 LLM 的 id 是伺服器的 `fact-…`，接著拿它去 `edit_memory`、`recall_memory`、`forget` 都打到遠端。
- 遠端暫時寫不進去（離線、逾時、中斷、正忙、金鑰或權限問題）存到本機時，檔名一律加 `local-` 前綴（編輯本來就在本機的舊記憶則維持原檔名），回覆會說「遠端暫時寫不進去，已先存在本機」，不會只說「我記下了」。
- 伺服器回報的同類仍有效事實（`sameKindActive`）會帶回給 LLM：「同類仍有效的事實：fact-…（內容），要取代請用 edit」。
- 讀到已失效的事實（伺服器回的 `validTo` 有值）時，內容與說明前面會標「【已失效】」。編輯這種事實不帶 `supersedes`，直接另存成新的一筆並註明（伺服器對已失效事實的 `supersedes` 也會回 404「找不到這筆事實」，兩邊行為一致）。
- 搜尋結果裡的對話紀錄（`episode-…`）標明「只供參考，不可開啟」；伺服器沒有單筆讀取對話紀錄的端點，內容已在搜尋結果裡，直接用 `episode-…` 讀取會得到說明用的錯誤，不會落到本機找不到。

編輯既有記憶（`edit_memory`）：

- `fact-` 開頭的記憶：寫入時帶 `supersedes`，舊的那筆被取代，回傳新的 id（同一段對話再改要用新的）。若要取代的那筆已被別處作廢或不存在，會改存成不帶 `supersedes` 的新事實，回覆註明「原記憶已被更新或不存在，已另存為新的一筆」；連新的一筆也存不進去才回錯誤「要取代的那筆記憶找不到…」。
  - 重送只在「帶了 `supersedes`、狀態 404、而且說明正是『找不到這筆事實』」時發生；其他錯誤（含別種 404：路徑錯、代理錯）都不重送，訊息是中性的「記憶服務拒絕請求（404）」。
  - 伺服器契約：`POST /remember` 在寫入操作鎖內執行，先逐一檢查 `supersedes`，找不到就回 404「找不到這筆事實」，通過檢查後才真正寫入，所以這種 404 一定沒有寫入，重送不會造成重複；路徑錯誤的 404 是另一句（沒有這個端點）。如果伺服器改了「找不到這筆事實」這句的字，編輯遇到 404 會直接回錯誤，不會另存成新事實。
- `entity-` 開頭的記憶：伺服器只能取代單一事實，沒有「取代整個人物」的說法，所以這類編輯會新增一筆事實、舊的仍在，回覆會註明。
- 遠端暫時寫不進去而存在本機時，本機檔名改用 `local-…`（不沿用 `fact-…`，否則恢復上線後會被遠端遮住），回覆註明「遠端暫時寫不進去，已先存在本機」。恢復上線後再編輯這筆 `local-…`，會在遠端新增一筆事實（沒有 `supersedes`），本機那份檔案仍留著，不會自動刪。
- `entity-` 的編輯寫入的事實，述語是人物名、內容是你給的新全文，語意上是「補一筆關於這個人物的說明」。

關於伺服器：這份文件描述的是用戶端與記憶服務之間的契約。記憶服務是作者自己的私人服務，外人要使用得自備相容這份契約的服務。

已知取捨：

- 如果中間有會先接受連線的代理（例如 `tailscale serve`），後端掛掉時用戶端看到的是「連線中斷」而不是「連不上」，所以寫入多半不會重試（避免同一筆寫兩次），直接改存本機。

- 寫入逾時或送出後中斷時，伺服器可能其實已經存好；筆電因為不能重送（會寫兩筆），改存本機，所以遠端與本機可能各有一份。恢復上線後本機那份不會自動送回，也不會跟遠端合併。
- `canWrite=false`（唯讀）的裝置整台當成離線，連讀取也走本機。
- 為了避免伺服器在 408、413 後關連線造成下一個請求送進壞連線，HTTP 連線池關掉，每個請求都重新連線（https 多一次握手，算在讀取逾時內）。
- 人設抓取失敗（例如伺服器回 500 但仍在線上）會退避重試最多 8 次；離線轉上線時也會再抓一次。同一時間最多一個刷新在跑，離線時不再重試，程式結束時取消。啟動刷新時會順手清掉快取資料夾裡的殘留暫存檔與舊格式的 `SOUL.md`、`USER.md`。
- 恢復上線的探測只驗證讀取端點（`/health`、`canWrite`、讀索引）。如果只有寫入端點壞掉（例如 `/remember` 單獨回 401 或 403），探測會成功、下一次寫入又轉離線，最差約每 30 秒來回一次。探測不能用寫入來驗證（會多寫一筆）。

安全注意事項：

- 金鑰存在 `config.json`。Unix 上經設定頁存設定時，只要 `memory_remote.token` 有值，檔案就寫成 0600；這個保護只涵蓋含 `memory_remote.token` 的那次寫入，`annuli` 等其他金鑰欄位、以及程式裡其他寫設定檔的地方不在範圍（它們覆寫既有檔時保留原權限）；Windows 沒有另外收緊。設定頁讀設定檔時會把整份內容（含金鑰）交給前端，這是既有做法（annuli 的金鑰一樣）。
- `endpoint` 可以用 `http://`，但金鑰與記憶內容會以明文送出。`http` 只建議用在本機或已加密的私有網路，跨網路請用 `https://`。
- 錯誤訊息與 log 只帶固定代碼與狀態碼，不帶伺服器回的文字與記憶內容。

## 跟 Claude Code auto-memory 的關係

刻意對齊。理由:

1. **Claude Code auto-memory 已驗證有用**(這個 session 就在用)
2. **可 portable**:你的 Claude Code memory 跟 Mori memory 用同款結構,理論上可互通
3. **Letta 研究結論**:filesystem-based 記憶不輸專門框架

未來可考慮:Mori 啟動時自動讀 Claude Code 的 `MEMORY.md` 當 seed(若有),反之亦然。前提是兩邊命名規約對齊。
