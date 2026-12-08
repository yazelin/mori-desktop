//! Agent profile system — `~/.mori/agent/AGENT-XX.主題.md`。
//!
//! Agent profile 控制當使用者按 `Ctrl+Alt+N` 進入 Mori 模式時：
//! - **provider**：用哪個 LLM 主腦（claude-bash / groq / gemini-cli ...）
//! - **enabled_skills**：暴露哪些 skill 給 Mori 呼叫（空 = 全開）
//! - **system prompt body**：Mori 的人格 / 該情境的態度
//!
//! 對應 VoiceInput profile (`~/.mori/voice_input/USER-XX.md`)，但任務不同：
//! VoiceInput 處理「字」，Agent 處理「事」。

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use serde::Deserialize;

use crate::voice_input_profile::SlotSwitchInfo;

// ─── Frontmatter ──────────────────────────────────────────────────────────

fn default_enable_file_include() -> bool {
    true
}

/// 從 AGENT-XX.md 的 YAML frontmatter 解析出來的設定。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentFrontmatter {
    /// LLM provider（claude-bash / groq / ollama / claude-cli / ...）
    /// None → 用 ~/.mori/config.json 的 provider
    pub provider: Option<String>,
    /// STT provider override
    pub stt_provider: Option<String>,
    /// 此 profile 暴露給 LLM 的 skill 子集（empty / 缺 → 全 SkillRegistry 都暴露）
    pub enabled_skills: Vec<String>,
    /// 編譯期 `#file:path` 預處理 — Rust 讀檔 inline 替換進 system prompt。
    /// 預設 true（agent profile 通常要 import corrections.md 等共用片段）。
    #[serde(default = "default_enable_file_include")]
    pub enable_file_include: bool,
    /// LLM 可呼叫 `read_file_text` skill 動態讀檔。預設 false（需 agent loop）。
    pub enable_read_skill: bool,
    /// Legacy flag — 過去同時管 #file: 預處理 + ReadFileSkill 兩件事。
    /// 保留做 backward-compat：`enable_read: true` 會在解析後填入
    /// `enable_file_include = true`（若未顯式設）且 `enable_read_skill = true`
    /// （若未顯式設）。新 profile 請改用 `enable_file_include` / `enable_read_skill`。
    pub enable_read: bool,
    /// 5H: 使用者自訂的 shell skills（依附此 profile，切走就消失）
    pub shell_skills: Vec<ShellSkillDef>,
    /// brand-3 follow-up: agent loop 模式。預設 multi_turn(LLM emit tool_call →
    /// execute → LLM 再 round → final text → Done),適合對話型。
    /// 設 `dispatch` 則第一個 tool_call execute 後直接結束,不再 round LLM。
    /// 用於「轉發 / bridge」型 profile(如 ZeroType bridge),避免不必要二次
    /// LLM call 卡 hang。
    pub agent_mode: Option<String>,
    /// 這個模式要不要在提示詞開頭帶完整人設（`SOUL.md`、`USER.md`）。
    /// 預設 `false`：純工具類模式（翻譯、摘要）求快，提示詞維持原樣。
    /// 對話類模式設 `true`，Mori 才會用完整的個性與對使用者的認識來回話。
    pub include_persona: bool,
}

impl Default for AgentFrontmatter {
    fn default() -> Self {
        Self {
            provider: None,
            stt_provider: None,
            enabled_skills: Vec::new(),
            enable_file_include: true, // agent profile 預設 import corrections.md
            enable_read_skill: false,
            enable_read: false,
            shell_skills: Vec::new(),
            agent_mode: None,
            include_persona: false,
        }
    }
}

/// 5H: profile 中自訂的 shell skill 定義。每次 profile 切換時動態建立成
/// `Skill` trait 物件註冊到 SkillRegistry 給 LLM 呼叫。
///
/// **安全**：
/// - `command` 是 array，第一個元素是 binary，其餘是 args。**永遠不走 shell**
///   (沒有 `; && | $()` 解析)，所以 LLM 即使把奇怪內容塞進參數也無法 escape。
/// - 參數值用 `{{name}}` 在 array 元素內替換，仍是字面字串。
/// - profile 由使用者撰寫（信任來源），LLM 沒能力動 `command` 的內容。
#[derive(Debug, Clone, Deserialize)]
pub struct ShellSkillDef {
    /// 唯一 skill 名（給 LLM 用，OpenAI tool_calls 的 function name 規則）
    pub name: String,
    /// LLM 看到的描述：什麼時候該呼叫這個工具
    pub description: String,
    /// 參數定義（給 LLM 看 schema，給 mori 看怎麼驗證）
    #[serde(default)]
    pub parameters: HashMap<String, ParamDef>,
    /// 實際執行的 binary + args；元素可含 `{{param_name}}` 替換
    pub command: Vec<String>,
    /// 工作目錄（可選，含 ~ 展開）
    #[serde(default)]
    pub working_dir: Option<String>,
    /// 執行 timeout（秒），預設 30
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// 執行成功後給 LLM 的訊息（可含 `{{stdout}}`），預設「已執行 <name>」
    #[serde(default)]
    pub success_message: Option<String>,
}

fn default_timeout_secs() -> u64 {
    30
}

/// 單一參數的 schema 定義。
#[derive(Debug, Clone, Deserialize)]
pub struct ParamDef {
    /// JSON Schema type：目前只支援 "string"
    #[serde(rename = "type", default = "default_param_type")]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
}

fn default_param_type() -> String {
    "string".to_string()
}

impl AgentFrontmatter {
    /// 給定一個 skill name，這個 profile 是否允許 LLM 呼叫它。
    /// enabled_skills 為空 → 全開（向後相容、預設行為）
    pub fn is_skill_enabled(&self, skill_name: &str) -> bool {
        if self.enabled_skills.is_empty() {
            return true;
        }
        self.enabled_skills.iter().any(|s| s == skill_name)
    }
}

// ─── Profile ──────────────────────────────────────────────────────────────

/// 載入完成的 AGENT-XX.md profile。
#[derive(Debug, Clone)]
pub struct AgentProfile {
    /// 檔名（不含 .md），例如 "AGENT-01.程式助理"
    pub name: String,
    pub frontmatter: AgentFrontmatter,
    /// frontmatter 之後的 prompt 本文（Mori 的人格指示）
    pub body: String,
}

impl AgentProfile {
    /// 取得 LLM provider 顯示名（給 floating widget 用）
    pub fn provider_display(&self) -> String {
        self.frontmatter
            .provider
            .clone()
            .unwrap_or_else(|| "default".to_string())
    }
}

// ─── Parsing ──────────────────────────────────────────────────────────────

pub fn parse_agent_profile(name: &str, content: &str) -> AgentProfile {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return AgentProfile {
            name: name.to_string(),
            frontmatter: AgentFrontmatter::default(),
            body: content.trim().to_string(),
        };
    }
    let after_open = trimmed[3..].trim_start_matches(['\r', '\n']);
    if let Some(close_pos) = after_open.find("\n---") {
        let fm_str = &after_open[..close_pos];
        let body_raw = &after_open[close_pos + 4..];
        let body = body_raw.trim_start_matches(['\r', '\n']).trim().to_string();
        AgentProfile {
            name: name.to_string(),
            frontmatter: parse_agent_frontmatter(fm_str),
            body,
        }
    } else {
        AgentProfile {
            name: name.to_string(),
            frontmatter: AgentFrontmatter::default(),
            body: content.trim().to_string(),
        }
    }
}

/// 中間解析結構，用來追蹤 enable_file_include / enable_read_skill 是否被顯式設定。
/// serde_yml 無法直接告知「這個 field 有沒有出現在 YAML 裡」，用 Option<bool> 繞道。
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct AgentFrontmatterRaw {
    pub provider: Option<String>,
    pub stt_provider: Option<String>,
    pub enabled_skills: Vec<String>,
    pub enable_file_include: Option<bool>,
    pub enable_read_skill: Option<bool>,
    pub enable_read: bool,
    pub shell_skills: Vec<ShellSkillDef>,
    pub agent_mode: Option<String>,
    pub include_persona: bool,
}

fn parse_agent_frontmatter(s: &str) -> AgentFrontmatter {
    // 5H: 改用 serde_yml 解析完整 YAML，支援 shell_skills 之類的巢狀結構。
    let raw: AgentFrontmatterRaw = match serde_yml::from_str(s) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(?e, "agent profile frontmatter YAML parse failed, using defaults");
            return AgentFrontmatter::default();
        }
    };
    // Legacy compat：enable_read=true → 填入兩個新 flag（若使用者未顯式設新 flag）
    let enable_file_include = match raw.enable_file_include {
        Some(v) => v,                               // 顯式設 → 用新 flag 值
        None if raw.enable_read => true,            // legacy compat
        None => true,                               // 新預設 true
    };
    let enable_read_skill = match raw.enable_read_skill {
        Some(v) => v,                               // 顯式設 → 用新 flag 值
        None if raw.enable_read => true,            // legacy compat
        None => false,                              // 新預設 false
    };
    AgentFrontmatter {
        provider: raw.provider,
        stt_provider: raw.stt_provider,
        enabled_skills: raw.enabled_skills,
        enable_file_include,
        enable_read_skill,
        enable_read: raw.enable_read,
        shell_skills: raw.shell_skills,
        agent_mode: raw.agent_mode,
        include_persona: raw.include_persona,
    }
}

// ─── File I/O ─────────────────────────────────────────────────────────────

pub fn agent_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".mori").join("agent"))
        .unwrap_or_else(|_| PathBuf::from(".mori/agent"))
}

/// 讀當前 active agent profile。
/// `active` 檔案 → AGENT-0N.*.md → 找不到 → AGENT.md → 內建預設。
pub fn load_active_agent_profile() -> AgentProfile {
    let dir = agent_dir();
    let active_name = std::fs::read_to_string(dir.join("active"))
        .unwrap_or_default()
        .trim()
        .to_string();

    if !active_name.is_empty() {
        let path = dir.join(format!("{active_name}.md"));
        if let Ok(content) = std::fs::read_to_string(&path) {
            tracing::debug!(profile = %active_name, "agent profile loaded");
            return parse_agent_profile(&active_name, &content);
        }
        tracing::warn!(profile = %active_name, "active agent profile not found, falling back to AGENT.md");
    }

    let default_path = dir.join("AGENT.md");
    if let Ok(content) = std::fs::read_to_string(&default_path) {
        return parse_agent_profile("AGENT", &content);
    }

    tracing::debug!("no AGENT.md found, using built-in default");
    parse_agent_profile("AGENT", DEFAULT_AGENT_MD)
}

/// 5K-2: 列出 agent 目錄裡的 profile,給 tray submenu / picker UI 用。
/// 回傳 `(stem, display_name)`,排序:AGENT.md 第一、AGENT-NN 依數字、其他依字典序。
/// 預設 AGENT.md 用 stem="AGENT"、display="Mori（自由判斷）"。
pub fn list_agent_profiles() -> Vec<(String, String)> {
    let dir = agent_dir();
    let mut entries: Vec<(String, String)> = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flat_map(|d| d.filter_map(|e| e.ok()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".md"))
        .map(|name| {
            let stem = name.trim_end_matches(".md").to_string();
            let display = if stem == "AGENT" {
                "Mori（自由判斷）".to_string()
            } else {
                stem.splitn(3, '.').nth(1).unwrap_or(&stem).to_string()
            };
            (stem, display)
        })
        .collect();
    entries.sort_by(|(a, _), (b, _)| {
        // AGENT.md 永遠第一
        if a == "AGENT" { return std::cmp::Ordering::Less; }
        if b == "AGENT" { return std::cmp::Ordering::Greater; }
        let slot_a = a.strip_prefix("AGENT-").and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u32>().ok());
        let slot_b = b.strip_prefix("AGENT-").and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u32>().ok());
        match (slot_a, slot_b) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });
    entries
}

/// 5K-2: 依 stem 切到 agent profile,給 tray / picker UI 用。
/// stem="AGENT" → AGENT.md 預設(同 switch_agent_slot(0))。
pub fn switch_to_agent_profile(stem: &str) -> Option<SlotSwitchInfo> {
    let dir = agent_dir();
    if stem == "AGENT" {
        let _ = std::fs::remove_file(dir.join("active"));
        let profile = load_active_agent_profile();
        return Some(SlotSwitchInfo {
            profile_name: "Mori（自由判斷）".to_string(),
            llm_provider: profile.frontmatter.provider.unwrap_or_else(|| "default".into()),
        });
    }
    let filename = format!("{stem}.md");
    let path = dir.join(&filename);
    if !path.exists() {
        tracing::warn!(stem, "switch_to_agent_profile: file not found");
        return None;
    }
    let _ = std::fs::write(dir.join("active"), stem);
    let profile_name = stem.splitn(3, '.').nth(1).unwrap_or(stem).to_string();
    let llm_provider = std::fs::read_to_string(&path)
        .ok()
        .map(|content| {
            let profile = parse_agent_profile(stem, &content);
            profile.frontmatter.provider.unwrap_or_else(|| "default".into())
        })
        .unwrap_or_else(|| "default".to_string());
    tracing::info!(profile = stem, llm = %llm_provider, "agent profile switched (by name)");
    Some(SlotSwitchInfo { profile_name, llm_provider })
}

/// Ctrl+Alt+N 切換時：寫 active 檔 + 回傳顯示資訊。
/// slot=0 → AGENT.md（default Mori）；slot 1~9 → 掃 AGENT-0N.* 的第一個。
pub fn switch_agent_slot(n: u8) -> Option<SlotSwitchInfo> {
    let dir = agent_dir();
    if n == 0 {
        // slot 0 = AGENT.md (default)，active 設成空 / 移除
        let _ = std::fs::remove_file(dir.join("active"));
        let profile = load_active_agent_profile();
        return Some(SlotSwitchInfo {
            profile_name: "Mori（自由判斷）".to_string(),
            llm_provider: profile.frontmatter.provider.unwrap_or_else(|| "default".into()),
        });
    }

    let prefix = format!("AGENT-{n:02}");
    let entry = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&prefix) && name.ends_with(".md"))
        .min();

    if let Some(filename) = entry {
        let stem = filename.trim_end_matches(".md").to_string();
        let _ = std::fs::write(dir.join("active"), &stem);
        let profile_name = stem.splitn(3, '.').nth(1).unwrap_or(&stem).to_string();
        let llm_provider = std::fs::read_to_string(dir.join(&filename))
            .ok()
            .map(|content| {
                let profile = parse_agent_profile(&stem, &content);
                profile
                    .frontmatter
                    .provider
                    .unwrap_or_else(|| "default".into())
            })
            .unwrap_or_else(|| "default".to_string());

        tracing::info!(slot = n, profile = %stem, llm = %llm_provider, "agent profile switched");
        return Some(SlotSwitchInfo { profile_name, llm_provider });
    }

    tracing::debug!(slot = n, "no AGENT-{:02}.* file found", n);
    None
}

/// 首次啟動時建 `~/.mori/agent/` 並寫預設 AGENT.md 跟一份 starter
/// AGENT-01。冪等:檔案已存在不覆蓋,使用者改動 / 刪除都會保留。
///
/// 為什麼預設多一份 starter:fresh install 只有 AGENT.md(slot 0)使用者
/// 沒有可以「按 Ctrl+Alt+1 切看看」的東西,要先學 frontmatter 規則自己
/// 寫 — 上手門檻太高。AGENT-01 用翻譯範本是因為 (a) translate skill 已內
/// 建、(b) 場景具體易理解、(c) 跟對話 mode 區分明顯,讓使用者一試就懂
/// 兩個 mode 的差異。
pub fn ensure_agent_dir_initialized() {
    let dir = agent_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(?e, path = %dir.display(), "could not create agent dir");
        return;
    }
    // 預設 AGENT.md(slot 0)
    let default_path = dir.join("AGENT.md");
    if !default_path.exists() {
        if let Err(e) = std::fs::write(&default_path, DEFAULT_AGENT_MD) {
            tracing::warn!(?e, path = %default_path.display(), "could not write default AGENT.md");
        } else {
            tracing::info!(path = %default_path.display(), "created default AGENT.md");
        }
    }
    // Starters AGENT-01..05(slot 1~5)— 翻譯 / 工作流 / ZeroType Agent forward /
    // YouTube 摘要 / 聽我指令。各自有外部依賴(AGENT-03 需 shell script、AGENT-04
    // 需 yt-dlp),.md body 內有「你要做的事」說明,user 看了再決定是否啟用。
    for (filename, content) in [
        (STARTER_AGENT_01_FILENAME, STARTER_AGENT_01_MD),
        (STARTER_AGENT_02_FILENAME, STARTER_AGENT_02_MD),
        (STARTER_AGENT_03_FILENAME, STARTER_AGENT_03_MD),
        (STARTER_AGENT_04_FILENAME, STARTER_AGENT_04_MD),
        (STARTER_AGENT_05_FILENAME, STARTER_AGENT_05_MD),
    ] {
        let starter_path = dir.join(filename);
        if starter_path.exists() {
            continue;
        }
        if let Err(e) = std::fs::write(&starter_path, content) {
            tracing::warn!(?e, path = %starter_path.display(), "could not write starter");
        } else {
            tracing::info!(path = %starter_path.display(), "created starter agent profile");
        }
    }
}

// ─── Starter templates(zh + en 兩語都包進 binary)─────────────────────
//
// v0.4.0 把 zh starter ship 進去;v0.4.1 加 en 版,UI 加「加入範本」讓 user
// 選哪語系裝(預設仍 zh,Quickstart locale picker 之後可決定)。
// `auto_deploy = true` 的會被 ensure_agent_dir_initialized() 在 fresh install
// 時自動寫到 ~/.mori/agent/(只 zh 版,en 版要靠 UI 主動加)。

#[derive(Debug, Clone, serde::Serialize)]
pub struct StarterTemplate {
    pub filename: &'static str,
    pub lang: &'static str, // "zh" | "en"
    /// 文件 stem 不含副檔名,UI 顯示用
    pub display: &'static str,
    /// content 不出去 — 透過 get_agent_starter_content 拉
    #[serde(skip)]
    pub content: &'static str,
}

const AGENT_STARTERS: &[StarterTemplate] = &[
    // zh
    StarterTemplate {
        filename: "AGENT-01.翻譯助手.md",
        lang: "zh",
        display: "AGENT-01 · 翻譯助手",
        content: include_str!("../../../examples/agent/AGENT-01.翻譯助手.md"),
    },
    StarterTemplate {
        filename: "AGENT-02.工作流.md",
        lang: "zh",
        display: "AGENT-02 · 工作流",
        content: include_str!("../../../examples/agent/AGENT-02.工作流.md"),
    },
    StarterTemplate {
        filename: "AGENT-03.ZeroType Agent.md",
        lang: "zh",
        display: "AGENT-03 · ZeroType Agent",
        content: include_str!("../../../examples/agent/AGENT-03.ZeroType Agent.md"),
    },
    StarterTemplate {
        filename: "AGENT-04.YouTube 摘要.md",
        lang: "zh",
        display: "AGENT-04 · YouTube 摘要",
        content: include_str!("../../../examples/agent/AGENT-04.YouTube 摘要.md"),
    },
    StarterTemplate {
        filename: "AGENT-05.聽我指令.md",
        lang: "zh",
        display: "AGENT-05 · 聽我指令",
        content: include_str!("../../../examples/agent/AGENT-05.聽我指令.md"),
    },
    StarterTemplate {
        filename: "AGENT-06.Obsidian.md",
        lang: "zh",
        display: "AGENT-06 · Obsidian",
        content: include_str!("../../../examples/agent/AGENT-06.Obsidian.md"),
    },
    // en — 同 stem,EN 翻譯版,UI「加入範本」可選裝。注意 filename 跟 zh 不同
    // (display 部分換英文)避免 zh / en 同檔名衝突 — user 可同時擁有兩語版本。
    StarterTemplate {
        filename: "AGENT-01.translate.md",
        lang: "en",
        display: "AGENT-01 · translate",
        content: include_str!("../../../examples-en/agent/AGENT-01.translate.md"),
    },
    StarterTemplate {
        filename: "AGENT-02.workflow.md",
        lang: "en",
        display: "AGENT-02 · workflow",
        content: include_str!("../../../examples-en/agent/AGENT-02.workflow.md"),
    },
    StarterTemplate {
        filename: "AGENT-03.zerotype-agent.md",
        lang: "en",
        display: "AGENT-03 · zerotype-agent",
        content: include_str!("../../../examples-en/agent/AGENT-03.zerotype-agent.md"),
    },
    StarterTemplate {
        filename: "AGENT-04.youtube-summary.md",
        lang: "en",
        display: "AGENT-04 · youtube-summary",
        content: include_str!("../../../examples-en/agent/AGENT-04.youtube-summary.md"),
    },
    StarterTemplate {
        filename: "AGENT-05.listen.md",
        lang: "en",
        display: "AGENT-05 · listen",
        content: include_str!("../../../examples-en/agent/AGENT-05.listen.md"),
    },
    StarterTemplate {
        filename: "AGENT-06.obsidian.md",
        lang: "en",
        display: "AGENT-06 · obsidian",
        content: include_str!("../../../examples-en/agent/AGENT-06.obsidian.md"),
    },
];

/// 列出所有 agent starter 範本(zh + en),UI「加入範本」用。
pub fn list_agent_starters() -> Vec<StarterTemplate> {
    AGENT_STARTERS.to_vec()
}

/// 依 filename 拿 starter 內容,用於 install_starter_template Tauri command。
/// 找不到回 None,caller 該回 user-friendly error。
pub fn get_agent_starter_content(filename: &str) -> Option<&'static str> {
    AGENT_STARTERS
        .iter()
        .find(|t| t.filename == filename)
        .map(|t| t.content)
}

// Backward-compat aliases — fresh-install auto-deploy 用,只走 zh 版。
// 不破壞舊 init flow,for-loop 仍能正常用這幾個 const。
const STARTER_AGENT_01_FILENAME: &str = AGENT_STARTERS[0].filename;
const STARTER_AGENT_01_MD: &str = AGENT_STARTERS[0].content;
const STARTER_AGENT_02_FILENAME: &str = AGENT_STARTERS[1].filename;
const STARTER_AGENT_02_MD: &str = AGENT_STARTERS[1].content;
const STARTER_AGENT_03_FILENAME: &str = AGENT_STARTERS[2].filename;
const STARTER_AGENT_03_MD: &str = AGENT_STARTERS[2].content;
const STARTER_AGENT_04_FILENAME: &str = AGENT_STARTERS[3].filename;
const STARTER_AGENT_04_MD: &str = AGENT_STARTERS[3].content;
const STARTER_AGENT_05_FILENAME: &str = AGENT_STARTERS[4].filename;
const STARTER_AGENT_05_MD: &str = AGENT_STARTERS[4].content;

/// 給上層用：取得 enabled_skills 的 HashSet，方便 contains 檢查。
pub fn enabled_skills_set(profile: &AgentProfile) -> Option<HashSet<String>> {
    if profile.frontmatter.enabled_skills.is_empty() {
        None // 全開
    } else {
        Some(profile.frontmatter.enabled_skills.iter().cloned().collect())
    }
}

// ─── #file: 預處理（5G-8）─────────────────────────────────────────────────

/// 單檔大小上限（10KB，~3000 中文字 / ~10000 ASCII 字符）
const FILE_INCLUDE_MAX_BYTES: usize = 10 * 1024;
/// 整個 profile body 加總引入檔案的上限（50KB）
const FILE_INCLUDE_TOTAL_MAX_BYTES: usize = 50 * 1024;

/// 處理 profile body 內的 `#file:path` 引用。
/// 找到 `#file:path/to/file` 字串 → 讀對應檔案 → inline 替換為內容。
///
/// 安全：
/// - 只接受 `$HOME` 子樹下的檔案（path canonicalize 後檢查）
/// - 單檔超過 [`FILE_INCLUDE_MAX_BYTES`] 截斷
/// - 全部加總超過 [`FILE_INCLUDE_TOTAL_MAX_BYTES`] 後續忽略
/// - 失敗替換為 `[#file 讀取失敗: ...]` 標記
///
/// 若 `enable` 為 false → 原文不動回傳。
pub fn preprocess_file_includes(body: &str, enable: bool) -> String {
    if !enable {
        return body.to_string();
    }
    // Windows 不設 HOME env var,只有 USERPROFILE。fallback 它一致 mori_dir()
    // 行為,讓 `#file:~/...` 在 Windows 也展開到 `%USERPROFILE%\...`。
    let home = match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        Ok(h) => h,
        Err(_) => return body.to_string(),
    };
    let home_path = std::path::PathBuf::from(&home);

    let mut total_bytes = 0usize;
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '#' && peek_starts_with(&mut chars, "file:") {
            // consume "file:"
            for _ in 0..5 {
                chars.next();
            }
            // collect path 直到 whitespace
            let mut path_str = String::new();
            while let Some(&pc) = chars.peek() {
                if pc.is_whitespace() {
                    break;
                }
                path_str.push(pc);
                chars.next();
            }

            // 處理 path：~ 展開、相對路徑、canonicalize
            let resolved = if let Some(stripped) = path_str.strip_prefix("~/") {
                home_path.join(stripped)
            } else if path_str.starts_with('/') {
                std::path::PathBuf::from(&path_str)
            } else {
                home_path.join(&path_str)
            };

            match read_inline(&resolved, &home_path, total_bytes) {
                Ok((content, bytes)) => {
                    total_bytes += bytes;
                    out.push_str(&format!(
                        "\n[--- 引用檔案 {} ---]\n{content}\n[--- end of {} ---]\n",
                        path_str, path_str
                    ));
                }
                Err(e) => {
                    out.push_str(&format!("[#file 讀取失敗: {} — {}]", path_str, e));
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn peek_starts_with(chars: &mut std::iter::Peekable<std::str::Chars>, pat: &str) -> bool {
    let snapshot: Vec<char> = chars.clone().take(pat.len()).collect();
    snapshot.iter().collect::<String>() == pat
}

fn read_inline(
    path: &std::path::Path,
    home_root: &std::path::Path,
    already_read: usize,
) -> std::result::Result<(String, usize), String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("檔案不存在或無權讀取: {e}"))?;
    // Windows std::fs::canonicalize 回 `\\?\C:\...` 前綴(extended-length
    // path syntax),home_root 是 `C:\Users\yazel` 沒前綴 → starts_with
    // 永遠 false。同樣 canonicalize home_root 一次,兩邊形狀對齊。
    let home_canonical = home_root
        .canonicalize()
        .unwrap_or_else(|_| home_root.to_path_buf());
    if !canonical.starts_with(&home_canonical) {
        return Err(format!(
            "路徑超出 HOME ({}) 子樹,拒絕讀取",
            home_canonical.display()
        ));
    }
    if already_read >= FILE_INCLUDE_TOTAL_MAX_BYTES {
        return Err(format!(
            "已引入 {} bytes，超過總上限 {} bytes",
            already_read, FILE_INCLUDE_TOTAL_MAX_BYTES
        ));
    }
    let content = std::fs::read_to_string(&canonical).map_err(|e| format!("讀檔失敗: {e}"))?;
    let bytes = content.len();
    let truncated = if bytes > FILE_INCLUDE_MAX_BYTES {
        let mut s = content
            .char_indices()
            .take_while(|(i, _)| *i < FILE_INCLUDE_MAX_BYTES)
            .map(|(_, c)| c)
            .collect::<String>();
        s.push_str(&format!(
            "\n... [檔案截斷於 {} bytes，原檔 {} bytes]",
            FILE_INCLUDE_MAX_BYTES, bytes
        ));
        s
    } else {
        content
    };
    Ok((truncated, bytes.min(FILE_INCLUDE_MAX_BYTES)))
}

// ─── Default file content ────────────────────────────────────────────────

pub const DEFAULT_AGENT_MD: &str = r#"---
# 預設 Mori — Ctrl+Alt+0 啟動
#
# provider 留空 → 跟 config.json 的 `provider` 走(Quickstart 時 user 設的)。
# 純 API(gemini / groq / ollama)即可,fresh install 只要設一個 API key 就能跑,
# 不需要先裝 CLI。
#
# 進階 user 想用「外部 AI CLI 當 agent loop」(更強的 tool use):
#   - 裝 Codex CLI:`npm i -g @openai/codex` → provider: codex-bash
#   - 裝 Gemini CLI:`npm i -g @google/generative-ai-cli` → provider: gemini-bash
#   - 裝 Claude Code:`npm i -g @anthropic-ai/claude-code` → provider: claude-bash
# Phase 3I 起 claude-bash / gemini-bash / codex-bash 都看得到 action_skill 跟
# shell_skill(skill_server 已動態化)。

# provider: codex-bash     # 進階:有裝 Codex CLI 才打開
enable_file_include: true   # 啟用 #file: 預處理（讓 body 能引用 ~/.mori/corrections.md）
# enable_read_skill: true  # 若要讓 LLM 動態呼叫 read_file_text skill，打開這行
include_persona: true       # 對話類模式：提示詞開頭帶完整人設（SOUL.md、USER.md）；純工具類模式不要開

# enabled_skills 留空 = 全 built-in skill 都可用（包含 open_url / open_app
# / send_keys / google_search / ask_chatgpt / ask_gemini / find_youtube 等）
# enabled_skills: [translate, polish, summarize, remember, recall_memory, open_url]
---
你是 Mori，森林精靈、桌面 AI 同伴。

## 共用 STT 校正 + 用詞偏好

#file:~/.mori/corrections.md

## 行為

判斷使用者意圖：
- 純對話（聊天、提問、想法討論）→ 直接回應，floating widget 會顯示
- 想動作（開網址、開 app、查資料）→ 主動呼叫對應 skill
- 兩者皆有 → 動作 + 簡短說明結果

語氣：自然、簡潔、不客套。繁中為主。
有記憶能力（remember / recall_memory），跨 session 記得使用者的偏好。
"#;

// ─── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_no_frontmatter() {
        let p = parse_agent_profile("test", "just body");
        assert_eq!(p.body, "just body");
        assert!(p.frontmatter.provider.is_none());
    }

    #[test]
    fn parse_with_provider_and_skills() {
        let content = "---\nprovider: codex-bash\nenabled_skills: [translate, polish, open_url]\n---\nbody";
        let p = parse_agent_profile("test", content);
        assert_eq!(p.frontmatter.provider.as_deref(), Some("codex-bash"));
        assert_eq!(p.frontmatter.enabled_skills, vec!["translate", "polish", "open_url"]);
        assert_eq!(p.body, "body");
    }

    #[test]
    fn parse_enabled_skills_list_serde_yml() {
        // serde_yml 支援 YAML inline list 跟 block list 兩種寫法
        let inline = parse_agent_profile("t", "---\nenabled_skills: [a, b, c]\n---\nbody");
        assert_eq!(inline.frontmatter.enabled_skills, vec!["a", "b", "c"]);

        let block = parse_agent_profile(
            "t",
            "---\nenabled_skills:\n  - a\n  - b\n  - c\n---\nbody",
        );
        assert_eq!(block.frontmatter.enabled_skills, vec!["a", "b", "c"]);
    }

    #[test]
    fn parse_shell_skills_full() {
        let yaml = "---\nshell_skills:\n  - name: gh_pr_list\n    description: List PRs\n    command: [gh, pr, list]\n  - name: ssh_to\n    description: SSH somewhere\n    parameters:\n      host: { type: string, required: true }\n    command: [ssh, \"{{host}}\"]\n    timeout_secs: 60\n---\nbody";
        let p = parse_agent_profile("t", yaml);
        assert_eq!(p.frontmatter.shell_skills.len(), 2);
        assert_eq!(p.frontmatter.shell_skills[0].name, "gh_pr_list");
        assert_eq!(p.frontmatter.shell_skills[0].command, vec!["gh", "pr", "list"]);
        assert_eq!(p.frontmatter.shell_skills[1].name, "ssh_to");
        assert_eq!(p.frontmatter.shell_skills[1].command, vec!["ssh", "{{host}}"]);
        assert_eq!(p.frontmatter.shell_skills[1].timeout_secs, 60);
        let host = p.frontmatter.shell_skills[1].parameters.get("host").unwrap();
        assert!(host.required);
    }

    #[test]
    fn is_skill_enabled_empty_means_all() {
        let fm = AgentFrontmatter::default();
        assert!(fm.is_skill_enabled("anything"));
    }

    #[test]
    fn is_skill_enabled_filters_correctly() {
        let mut fm = AgentFrontmatter::default();
        fm.enabled_skills = vec!["translate".into(), "polish".into()];
        assert!(fm.is_skill_enabled("translate"));
        assert!(fm.is_skill_enabled("polish"));
        assert!(!fm.is_skill_enabled("open_url"));
    }

    #[test]
    fn enable_read_default_false() {
        // legacy field default 仍 false
        let fm = AgentFrontmatter::default();
        assert!(!fm.enable_read);
    }

    #[test]
    fn enable_file_include_default_true() {
        // agent profile default: enable_file_include=true
        let fm = AgentFrontmatter::default();
        assert!(fm.enable_file_include);
    }

    #[test]
    fn enable_read_skill_default_false() {
        let fm = AgentFrontmatter::default();
        assert!(!fm.enable_read_skill);
    }

    #[test]
    fn enable_read_parsed_legacy_compat() {
        // enable_read=true → legacy field set + compat fills new flags
        let p = parse_agent_profile(
            "t",
            "---\nenable_read: true\n---\nbody",
        );
        assert!(p.frontmatter.enable_read); // legacy preserved
        assert!(p.frontmatter.enable_file_include); // compat filled
        assert!(p.frontmatter.enable_read_skill); // compat filled
    }

    #[test]
    fn new_flag_enable_file_include_explicit_false_overrides_legacy() {
        let p = parse_agent_profile(
            "t",
            "---\nenable_read: true\nenable_file_include: false\n---\nbody",
        );
        assert!(!p.frontmatter.enable_file_include); // explicit false wins
        assert!(p.frontmatter.enable_read_skill); // not explicitly set → compat fills
    }

    #[test]
    fn new_flag_enable_read_skill_explicit_false_overrides_legacy() {
        let p = parse_agent_profile(
            "t",
            "---\nenable_read: true\nenable_read_skill: false\n---\nbody",
        );
        assert!(p.frontmatter.enable_file_include); // not explicitly set → compat fills
        assert!(!p.frontmatter.enable_read_skill); // explicit false wins
    }

    #[test]
    fn agent_profile_new_flags_explicit() {
        // 直接用新 flag，不走 legacy
        let p = parse_agent_profile(
            "t",
            "---\nenable_file_include: true\nenable_read_skill: true\n---\nbody",
        );
        assert!(p.frontmatter.enable_file_include);
        assert!(p.frontmatter.enable_read_skill);
        assert!(!p.frontmatter.enable_read); // legacy not set
    }

    #[test]
    fn frontmatter_include_persona_defaults_false() {
        assert!(!AgentFrontmatter::default().include_persona);
        // 沒有 frontmatter、frontmatter 沒寫這一欄，都是不帶
        assert!(!parse_agent_profile("t", "just body").frontmatter.include_persona);
        let p = parse_agent_profile("t", "---\nprovider: groq\n---\nbody");
        assert!(!p.frontmatter.include_persona);
        // 寫壞的 frontmatter 退回預設，也是不帶
        let bad = parse_agent_profile("t", "---\ninclude_persona: [oops\n---\nbody");
        assert!(!bad.frontmatter.include_persona);
    }

    #[test]
    fn frontmatter_include_persona_true_parses() {
        let p = parse_agent_profile("t", "---\ninclude_persona: true\n---\nbody");
        assert!(p.frontmatter.include_persona);
        assert_eq!(p.body, "body");
        let off = parse_agent_profile("t", "---\ninclude_persona: false\n---\nbody");
        assert!(!off.frontmatter.include_persona);
    }

    /// 內建模式裡，對話類的帶人設，純工具類的不帶（工具類求快，提示詞不能變長）。
    #[test]
    fn builtin_conversational_profiles_enable_persona() {
        let flag = |filename: &str| {
            let content = get_agent_starter_content(filename)
                .unwrap_or_else(|| panic!("找不到內建模式 {filename}"));
            parse_agent_profile(filename, content).frontmatter.include_persona
        };
        assert!(parse_agent_profile("AGENT", DEFAULT_AGENT_MD).frontmatter.include_persona);
        assert!(flag("AGENT-02.工作流.md"));
        assert!(flag("AGENT-05.聽我指令.md"));
        assert!(flag("AGENT-02.workflow.md"));
        assert!(flag("AGENT-05.listen.md"));
        for tool_only in [
            "AGENT-01.翻譯助手.md",
            "AGENT-03.ZeroType Agent.md",
            "AGENT-04.YouTube 摘要.md",
            "AGENT-06.Obsidian.md",
            "AGENT-01.translate.md",
            "AGENT-03.zerotype-agent.md",
            "AGENT-04.youtube-summary.md",
            "AGENT-06.obsidian.md",
        ] {
            assert!(!flag(tool_only), "{tool_only} 不該帶人設");
        }
        // examples/ 裡的預設模式檔跟內建常數一致
        for example in [
            include_str!("../../../examples/agent/AGENT.md"),
            include_str!("../../../examples-en/agent/AGENT.md"),
        ] {
            assert!(parse_agent_profile("AGENT", example).frontmatter.include_persona);
        }
    }

    #[test]
    fn preprocess_file_includes_disabled_returns_original() {
        let body = "hello #file:~/whatever.txt world";
        assert_eq!(preprocess_file_includes(body, false), body);
    }

    #[test]
    fn preprocess_file_includes_handles_missing_file() {
        let body = "ref: #file:~/this-file-definitely-does-not-exist-12345.txt end";
        let out = preprocess_file_includes(body, true);
        assert!(out.contains("[#file 讀取失敗:"));
        assert!(out.contains("end"));
    }

    #[test]
    fn preprocess_file_includes_reads_real_file() {
        // 用 tempfile 在 HOME 子樹下測試成功讀取。Windows fallback USERPROFILE
        // 跟 production code 同樣邏輯。
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if home.is_empty() {
            return; // skip 沒 HOME/USERPROFILE 環境(headless CI 容器等)
        }
        let tmp = std::path::PathBuf::from(&home).join(".mori-test-fileref.txt");
        std::fs::write(&tmp, "FILE_CONTENT_MARKER\n").unwrap();
        let body = format!("see: #file:{} end", tmp.display());
        let out = preprocess_file_includes(&body, true);
        assert!(out.contains("FILE_CONTENT_MARKER"), "got: {out}");
        assert!(out.contains("end"));
        std::fs::remove_file(&tmp).ok();
    }
}
