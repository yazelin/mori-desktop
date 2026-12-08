//! 長期記憶系統。三層分離:Core / Working / Archival。
//!
//! 設計細節見 docs/memory.md。

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};

pub mod annuli;
pub mod fallback;
pub mod markdown;
pub mod remote;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryType {
    UserIdentity,
    Preference,
    SkillOutcome,
    Project,
    Reference,
    /// 5E-3:VoiceInput cleanup 用的「校正詞庫 / 專有名詞」記憶。
    /// 例如「Annuli 別翻成『安奴利』」、人名 / 公司名 / 慣用語 — 由 user 在
    /// Agent 模式 remember 寫入,VoiceInput 模式 read-only 注入到 cleanup prompt。
    VoiceDict,
    Other(String),
}

impl MemoryType {
    /// frontmatter `type: <X>` 的 canonical 字串。`Other` 直接回原值,
    /// 其餘走 snake_case 規格(對齊 markdown.rs frontmatter 寫出格式)。
    pub fn as_str(&self) -> String {
        match self {
            MemoryType::UserIdentity => "user_identity".into(),
            MemoryType::Preference => "preference".into(),
            MemoryType::SkillOutcome => "skill_outcome".into(),
            MemoryType::Project => "project".into(),
            MemoryType::Reference => "reference".into(),
            MemoryType::VoiceDict => "voice_dict".into(),
            MemoryType::Other(s) => s.clone(),
        }
    }

    /// frontmatter `type:` 字串 → variant。case-insensitive,接受 `-` / `_` /
    /// 無分隔符三種寫法(對齊既有 `parse_memory_type` 的彈性)。未知字串 →
    /// `Other(原值)`。
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "user_identity" | "user-identity" | "useridentity" => MemoryType::UserIdentity,
            "preference" => MemoryType::Preference,
            "skill_outcome" | "skill-outcome" | "skilloutcome" => MemoryType::SkillOutcome,
            "project" => MemoryType::Project,
            "reference" => MemoryType::Reference,
            "voice_dict" | "voice-dict" | "voicedict" => MemoryType::VoiceDict,
            other => MemoryType::Other(other.to_string()),
        }
    }
}

/// `write_with_outcome` 的結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteOutcome {
    /// 寫完之後這筆記憶的新 id（跟傳進去的不同時才有）。之後再改同一筆要用這個。
    pub new_id: Option<String>,
    /// 走了備案時的說明。
    pub note: Option<WriteNote>,
    /// 伺服器回報「同類仍然有效的事實」（`sameKindActive`，不含剛寫的這筆）。
    /// 要取代其中一筆請用 edit。
    pub same_kind_active: Vec<SameKindFact>,
}

/// 同類仍然有效的事實。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameKindFact {
    /// 例如 `fact-<id>`，可以直接拿去 edit。
    pub id: String,
    pub text: String,
}

impl WriteOutcome {
    /// 給 LLM 看的提醒；沒有同類事實就是空字串。
    pub fn same_kind_hint(&self) -> String {
        if self.same_kind_active.is_empty() {
            return String::new();
        }
        let list: Vec<String> = self
            .same_kind_active
            .iter()
            .map(|f| format!("{}（{}）", f.id, f.text))
            .collect();
        format!("同類仍有效的事實：{}，要取代請用 edit", list.join("、"))
    }
}

/// 寫入走了備案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteNote {
    /// 要取代的那筆記憶找不到（已被更新或不存在），改存成新的一筆。
    SupersededMissing,
    /// 遠端暫時寫不進去，已先存在本機。
    SavedLocally,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub id: String,
    pub name: String,
    pub description: String,
    pub memory_type: MemoryType,
    pub created: DateTime<Utc>,
    pub last_used: DateTime<Utc>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryIndexEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub memory_type: MemoryType,
}

#[derive(Debug, Clone)]
pub enum MemoryEvent {
    Written(Memory),
    Updated(Memory),
    Deleted(String),
}

/// 長期記憶 store 抽象。
///
/// Phase 1: [`markdown::LocalMarkdownMemoryStore`]
/// Phase 5+: VecMemoryStore(加 sqlite-vec 加速)
/// Phase 7+: SyncedMemoryStore(跨裝置 CRDT)
/// Phase 9+: AnnuliMcpMemoryStore(透過 MCP 接 Annuli)
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// 讀取索引(MEMORY.md)
    async fn read_index(&self) -> Result<Vec<MemoryIndexEntry>>;

    /// 讀取單一 memory
    async fn read(&self, id: &str) -> Result<Option<Memory>>;

    /// 寫入或更新
    async fn write(&self, memory: Memory) -> Result<()>;

    /// 寫入並回報結果細節（寫成幾號、有沒有走備案）。預設就是 `write`，什麼都不多報；
    /// 遠端記憶 store 會覆寫它。
    async fn write_with_outcome(&self, memory: Memory) -> Result<WriteOutcome> {
        self.write(memory).await?;
        Ok(WriteOutcome::default())
    }

    /// 搜尋(phase 1: grep + LLM 判斷;phase 5+: vector search)
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Memory>>;

    /// 刪除
    async fn delete(&self, id: &str) -> Result<()>;

    /// 訂閱事件流
    fn observe(&self) -> BoxStream<'static, MemoryEvent>;

    /// 5E-3:列出 `memory_type` 屬於 `types` 任一個的 Memory(整本讀進來)。
    /// 給 VoiceInput cleanup 注入「校正詞庫」用 — `voice_dict` 之類短小條目,
    /// 整本拼進 system prompt 還在合理 token 範圍內(<2KB)。
    ///
    /// 預設 impl 走 `read_index` + 逐筆 `read`(index 不存 type,要逐檔讀
    /// frontmatter 才知道 type 真值)。memory 通常 <50 篇,IO 量小不需 cache;
    /// 自己 impl `MemoryStore`(例 phase 5+ vector store)可以 override 走 index。
    async fn list_by_types(&self, types: &[MemoryType]) -> Result<Vec<Memory>> {
        if types.is_empty() {
            return Ok(Vec::new());
        }
        let entries = self.read_index().await?;
        let mut out = Vec::new();
        for entry in entries {
            let Some(mem) = self.read(&entry.id).await? else { continue };
            if types.iter().any(|t| t == &mem.memory_type) {
                out.push(mem);
            }
        }
        Ok(out)
    }

    /// 格式化 index 為 LLM context block(給 agent system prompt 注入用)。
    /// 預設 impl 走 `read_index()`,各 store 可 override(例 LocalMarkdown 有更快
    /// 的 inline 版本)。
    async fn read_index_as_context(&self) -> Result<String> {
        let entries = self.read_index().await?;
        if entries.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::new();
        out.push_str("# 長期記憶索引(若需細節,呼叫 recall_memory(id))\n\n");
        for entry in &entries {
            out.push_str(&format!(
                "- id=`{}` 「{}」 — {}\n",
                entry.id, entry.name, entry.description
            ));
        }
        Ok(out)
    }
}
