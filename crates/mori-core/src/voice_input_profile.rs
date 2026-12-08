//! Voice input profile system (5J 單層 profile + Rust context 注入).
//!
//! ## 檔案結構
//! ```text
//! ~/.mori/voice_input/
//!   USER-01.*.md   ← Alt+1 對應
//!   ...
//!   active         ← 一行，存當前選中的 profile 名稱（不含 .md）
//! ```
//!
//! ## 5J 之後（簡化）
//! - 不再有 SYSTEM.md 模板與 `{{CONTEXT.*}}` 佔位符
//! - profile body = 純人格 / cleanup 指示（使用者寫的）
//! - 時間 / 視窗 / 剪貼簿 / OS 等動態 context 由 mori-tauri 的 `build_context_section()`
//!   在 LLM call 之前拼到 system prompt 後面
//!
//! ## 5N 之後（key 大小寫整合）
//! - Frontmatter key 全部 case-insensitive：`enable_read` 跟 `ENABLE_READ` 視為等價，
//!   `provider` 跟 `Provider` 也行。canonical 寫法是 lowercase snake_case（跟
//!   Rust field 名一致）。
//! - 過去 voice profile 內 `enable_read: true` 因 parser 只認 SCREAMING_SNAKE 被
//!   silently 忽略 — 5N 修好了，會真的觸發 `#file:` 預處理。
//!
//! ## 5N+ 之後（過渡碼移除）
//! - **ZEROTYPE_AIPROMPT_\* / `ResolvedProvider::OpenAiCompat` 整套移除**:自訂
//!   OpenAI-compat 端點請寫 `provider: <custom-name>` + `~/.mori/config.json`
//!   `providers.<custom-name>`(`api_base` + `api_key_env` + `model`)。詳見
//!   `docs/providers.html`「進階:自訂 OpenAI-compat 端點」段。

use std::path::PathBuf;

use crate::voice_cleanup::CleanupLevel;

// ─── Context ──────────────────────────────────────────────────────────────

/// 熱鍵觸發瞬間 + STT 完成後收集的系統資訊，用來填入 SYSTEM.md 模板。
#[derive(Debug, Clone, Default)]
pub struct VoiceInputContext {
    pub current_time: String,
    pub today_date: String,
    pub os: String,
    /// 活躍視窗的 process 名稱（xdotool → /proc/pid/comm），失敗時為空字串
    pub process_name: String,
    /// process_name 的人類可讀版（目前相同，未來可做 display name 映射）
    pub active_app: String,
    /// 活躍視窗標題（xdotool getwindowname），失敗時為空字串
    pub window_title: String,
    /// 剪貼簿內容（1KB cap），無內容時為空字串
    pub clipboard: String,
    /// X11 PRIMARY selection（滑鼠反白文字，1.5KB cap），無時為空字串
    pub selected_text: String,
}

impl VoiceInputContext {
    pub fn new_now() -> Self {
        let now = chrono::Local::now();
        Self {
            current_time: now.format("%Y-%m-%d %H:%M:%S").to_string(),
            today_date: now.format("%Y-%m-%d").to_string(),
            os: std::env::consts::OS.to_string(),
            ..Default::default()
        }
    }
}

// ─── Frontmatter ──────────────────────────────────────────────────────────

/// 從 USER-*.md 的 YAML frontmatter 解析出來的設定。
/// 未知鍵靜默忽略,不熟悉的鍵丟進來不會炸。
#[derive(Debug, Clone)]
pub struct VoiceInputFrontmatter {
    // ── Type A flags（不需要 agent loop）──────────────────────────
    /// 處理完貼回（預設 true）
    pub enable_smart_paste: bool,
    /// 貼回後模擬 Enter（預設 false）
    pub enable_auto_enter: bool,

    // ── Type A flags — 編譯期 / Rust 端處理，不需要 agent loop ──────
    /// 編譯期 `#file:path` 預處理 — Rust 讀檔 inline 替換進 system prompt。
    /// 預設 true（voice profile 通常要 import 字典 / 共用 prompt 片段）。
    pub enable_file_include: bool,

    // ── Type B flags（有任何一個為 true → 走 agent loop）──────────
    pub enable_send_keys: bool,
    pub enable_open_url: bool,
    pub enable_open_app: bool,
    pub enable_google_search: bool,
    pub enable_ask_chatgpt: bool,
    pub enable_ask_gemini: bool,
    pub enable_find_youtube: bool,
    /// LLM 可呼叫 `read_file_text` skill 動態讀檔。預設 false（voice profile
    /// 不該 LLM tool call，只做 cleanup）。
    pub enable_read_skill: bool,
    pub enable_run_shell: bool,
    /// Legacy flag — 過去同時管 #file: 預處理 + ReadFileSkill 兩件事。
    /// 保留做 backward-compat parser：`enable_read: true` 會在解析後填入
    /// `enable_file_include = true`（若未顯式設）且 `enable_read_skill = true`
    /// （若未顯式設）。新 profile 請改用 `enable_file_include` / `enable_read_skill`。
    pub enable_read: bool,

    // ── mori 專屬鍵 ───────────────────────────────────────────────
    /// mori 具名 provider 快捷（groq / ollama / claude-bash / ... / 自訂 OpenAI-compat）。
    /// 自訂端點要在 `~/.mori/config.json` `providers.<name>` 設 api_base / api_key_env / model。
    pub provider: Option<String>,
    /// 覆蓋此 profile 的 STT provider（groq / whisper-local）
    pub stt_provider: Option<String>,
    /// 覆蓋此 profile 的 paste 快捷鍵：
    /// - `ctrl_v`（一般 app：VS Code / 瀏覽器 / 文字編輯器）
    /// - `ctrl_shift_v`（terminal：gnome-terminal / kitty / Claude Code 等 CLI 工具）
    /// 沒設時自動偵測 process name；偵測失敗（Wayland 原生視窗）退到 ctrl_v。
    pub paste_shortcut: Option<PasteShortcut>,
    /// 覆蓋全域 cleanup_level
    pub cleanup_level: Option<CleanupLevel>,
    /// 覆蓋全域 `voice_input.zh_variant`(tw / cn / none)
    pub zh_variant: Option<crate::voice_cleanup::ZhVariant>,
    /// 5E-3:cleanup LLM call 之前注入哪些 memory type 進 system prompt(read-only)。
    /// 用來給 VoiceInput 提供「校正詞庫 / 專有名詞 / 個人慣用語」之類 context,
    /// 例 `[voice_dict]`。Memory 寫入仍只走 Agent 模式。
    ///
    /// 語意:
    /// - `None` → fallback 到 config.json `voice_input.inject_memory_types`
    /// - `Some(vec![])` → 強制不 inject(即使 config 全域有設)
    /// - `Some([...])` → 用 profile 自己的清單
    pub inject_memory_types: Option<Vec<String>>,
}

/// 貼回游標時用哪組 ydotool 按鍵。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteShortcut {
    /// `Ctrl+V` — 大部分 GUI app（VS Code、瀏覽器、文字編輯器、聊天 app）
    CtrlV,
    /// `Ctrl+Shift+V` — terminal app（在 terminal 裡 Ctrl+V 是 literal ^V）
    CtrlShiftV,
}

impl Default for VoiceInputFrontmatter {
    fn default() -> Self {
        Self {
            enable_smart_paste: true,
            enable_auto_enter: false,
            enable_file_include: true, // voice profile 預設要 import 字典
            enable_send_keys: false,
            enable_open_url: false,
            enable_open_app: false,
            enable_google_search: false,
            enable_ask_chatgpt: false,
            enable_ask_gemini: false,
            enable_find_youtube: false,
            enable_read_skill: false,
            enable_run_shell: false,
            enable_read: false, // legacy, backward-compat
            provider: None,
            stt_provider: None,
            paste_shortcut: None,
            cleanup_level: None,
            zh_variant: None,
            inject_memory_types: None,
        }
    }
}

impl VoiceInputFrontmatter {
    /// 是否有任何 Type B flag 開啟（需要 agent loop）
    pub fn has_type_b_flags(&self) -> bool {
        self.enable_send_keys
            || self.enable_open_url
            || self.enable_open_app
            || self.enable_google_search
            || self.enable_ask_chatgpt
            || self.enable_ask_gemini
            || self.enable_find_youtube
            || self.enable_read_skill
            || self.enable_run_shell
    }

    /// 決定實際使用的 provider 名稱。`provider:` 有設用具名;沒設交給 routing。
    pub fn resolved_provider(&self) -> ResolvedProvider {
        if let Some(name) = &self.provider {
            return ResolvedProvider::Named(name.clone());
        }
        ResolvedProvider::Default
    }
}

/// profile 解析出來的 provider 決策。
#[derive(Debug, Clone)]
pub enum ResolvedProvider {
    /// 使用 mori 的具名 provider(groq / ollama / claude-bash / ... / 自訂 OpenAI-compat)
    Named(String),
    /// 沒有設定,交給呼叫端的 routing 決定
    Default,
}

impl ResolvedProvider {
    /// 給 UI 顯示用的簡短名稱(groq / gemini / ollama / claude-bash / 自訂 name)
    pub fn display_name(&self) -> String {
        match self {
            ResolvedProvider::Named(name) => name.clone(),
            ResolvedProvider::Default => "default".to_string(),
        }
    }
}

// ─── Profile ──────────────────────────────────────────────────────────────

/// 載入完成的 USER-*.md profile。
#[derive(Debug, Clone)]
pub struct VoiceInputProfile {
    /// 檔名（不含 .md），例如 "USER-01.朋友閒聊"
    pub name: String,
    pub frontmatter: VoiceInputFrontmatter,
    /// frontmatter 之後的 prompt 本文（注入至 {{CONTEXT.USER_PROMPT}}）
    pub body: String,
}

impl VoiceInputProfile {
    pub fn zh_variant_effective(&self) -> crate::voice_cleanup::ZhVariant {
        self.frontmatter
            .zh_variant
            .unwrap_or_else(crate::voice_cleanup::read_zh_variant)
    }

    pub fn cleanup_level_effective(&self) -> CleanupLevel {
        self.frontmatter
            .cleanup_level
            .unwrap_or_else(crate::voice_cleanup::read_cleanup_level)
    }
}

// ─── Parsing ──────────────────────────────────────────────────────────────

/// 從檔名 + 檔案內容解析出 VoiceInputProfile。
pub fn parse_profile(name: &str, content: &str) -> VoiceInputProfile {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return VoiceInputProfile {
            name: name.to_string(),
            frontmatter: VoiceInputFrontmatter::default(),
            body: content.trim().to_string(),
        };
    }

    // 跳過開頭的 ---（含換行）
    let after_open = trimmed[3..].trim_start_matches(['\r', '\n']);

    // 找結尾的 ---
    if let Some(close_pos) = after_open.find("\n---") {
        let fm_str = &after_open[..close_pos];
        let body_raw = &after_open[close_pos + 4..];
        let body = body_raw.trim_start_matches(['\r', '\n']).trim().to_string();
        VoiceInputProfile {
            name: name.to_string(),
            frontmatter: parse_frontmatter(fm_str),
            body,
        }
    } else {
        VoiceInputProfile {
            name: name.to_string(),
            frontmatter: VoiceInputFrontmatter::default(),
            body: content.trim().to_string(),
        }
    }
}

fn parse_frontmatter(s: &str) -> VoiceInputFrontmatter {
    let mut fm = VoiceInputFrontmatter::default();
    // 5N: 偵測 SCREAMING_SNAKE 舊寫法用，end-of-loop 統一 warn 一次。
    let mut deprecated_uppercase: Vec<String> = Vec::new();
    // 追蹤哪些新 flag 被顯式設定（用來 legacy compat 時判斷是否覆蓋）
    let mut explicit_file_include = false;
    let mut explicit_read_skill = false;

    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(colon) = line.find(':') else { continue };
        let raw_key = line[..colon].trim();
        let value = line[colon + 1..].trim();
        // 5N: key 全 case-insensitive — `enable_read` / `ENABLE_READ` 視為等價。
        // canonical 是 lowercase snake_case;SCREAMING_SNAKE 為過渡期 deprecated alias。
        let key = raw_key.to_ascii_lowercase();
        if raw_key.chars().any(|c| c.is_ascii_uppercase()) {
            deprecated_uppercase.push(raw_key.to_string());
        }

        match key.as_str() {
            // ── enable flags(canonical: lowercase enable_X)─────────────────
            "enable_smart_paste" => fm.enable_smart_paste = parse_bool(value),
            "enable_auto_enter" => fm.enable_auto_enter = parse_bool(value),
            "enable_file_include" => {
                fm.enable_file_include = parse_bool(value);
                explicit_file_include = true;
            }
            "enable_send_keys" => fm.enable_send_keys = parse_bool(value),
            "enable_open_url" => fm.enable_open_url = parse_bool(value),
            "enable_open_app" => fm.enable_open_app = parse_bool(value),
            "enable_google_search" => fm.enable_google_search = parse_bool(value),
            "enable_ask_chatgpt" => fm.enable_ask_chatgpt = parse_bool(value),
            "enable_ask_gemini" => fm.enable_ask_gemini = parse_bool(value),
            "enable_find_youtube" => fm.enable_find_youtube = parse_bool(value),
            "enable_read_skill" => {
                fm.enable_read_skill = parse_bool(value);
                explicit_read_skill = true;
            }
            "enable_run_shell" => fm.enable_run_shell = parse_bool(value),
            // legacy — backward-compat，新 profile 請用 enable_file_include / enable_read_skill
            "enable_read" => fm.enable_read = parse_bool(value),
            // ── mori 原生鍵 ────────────────────────────────────────────
            "provider" => fm.provider = non_empty(value),
            "stt_provider" => fm.stt_provider = non_empty(value),
            "paste_shortcut" => {
                fm.paste_shortcut = match value.to_lowercase().replace([' ', '-'], "_").as_str() {
                    "ctrl_v" | "ctrl+v" => Some(PasteShortcut::CtrlV),
                    "ctrl_shift_v" | "ctrl+shift+v" => Some(PasteShortcut::CtrlShiftV),
                    _ => None,
                };
            }
            "zh_variant" => fm.zh_variant = crate::voice_cleanup::ZhVariant::parse(value),
            "cleanup_level" => {
                fm.cleanup_level = match value {
                    "smart" => Some(CleanupLevel::Smart),
                    "minimal" => Some(CleanupLevel::Minimal),
                    "none" => Some(CleanupLevel::None),
                    _ => None,
                }
            }
            // 5E-3: inline array 寫法 `[voice_dict, glossary]`(hand-rolled
            // parser 不支援 YAML block list,只接 inline)。空 `[]` 表「強制不
            // inject」,跟「沒寫這行」(走 config fallback)語意不同。
            "inject_memory_types" => {
                fm.inject_memory_types = Some(parse_inline_string_array(value));
            }
            _ => {} // 未知鍵靜默忽略
        }
    }
    if !deprecated_uppercase.is_empty() {
        tracing::warn!(
            keys = ?deprecated_uppercase,
            "voice profile frontmatter 用了 SCREAMING_SNAKE 寫法,canonical 是 \
             lowercase snake_case — 例 ENABLE_READ → enable_read。下版可能移除大寫接受。",
        );
    }
    // Legacy compat：enable_read=true → 填入兩個新 flag（若使用者未顯式設新 flag）
    if fm.enable_read {
        if !explicit_file_include {
            fm.enable_file_include = true;
        }
        if !explicit_read_skill {
            fm.enable_read_skill = true;
        }
    }
    fm
}

fn parse_bool(s: &str) -> bool {
    matches!(s.to_lowercase().as_str(), "true" | "yes" | "1")
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// 5E-3:解析 inline YAML array 字串 `[a, b, "c"]` → `Vec<String>`。
/// 支援 quote(`"x"` / `'x'`)+ 空白容忍。不支援 block list(`- a` 多行)— 5N
/// hand-rolled line-parser 跨多行成本太高,沒這需求。
fn parse_inline_string_array(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner
        .split(',')
        .map(|tok| tok.trim().trim_matches(|c| c == '"' || c == '\''))
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}


// ─── 5E-3: VoiceInput memory inject 設定 ─────────────────────────────────

/// 從 `~/.mori/config.json` 讀 `voice_input.inject_memory_types`。沒設或失敗 → 空 vec。
/// 預期 JSON array of string,例 `["voice_dict"]`。
pub fn read_config_inject_memory_types() -> Vec<String> {
    let path = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|h| std::path::PathBuf::from(h).join(".mori").join("config.json"));
    let Some(path) = path else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    json.pointer("/voice_input/inject_memory_types")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// 5E-3:解析 profile → 一個 `Vec<MemoryType>`(經過 fallback chain)。
/// - profile.frontmatter.inject_memory_types = `Some(v)` → 用 v(空 = 強制不 inject)
/// - profile = `None` → 讀 config.json `voice_input.inject_memory_types`
/// - 都沒 → 空 vec
pub fn resolve_inject_memory_types(profile: &VoiceInputProfile) -> Vec<crate::memory::MemoryType> {
    let names = match &profile.frontmatter.inject_memory_types {
        Some(v) => v.clone(),
        None => read_config_inject_memory_types(),
    };
    names
        .iter()
        .map(|s| crate::memory::MemoryType::parse(s))
        .collect()
}

// ─── File I/O ─────────────────────────────────────────────────────────────

pub fn voice_input_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".mori").join("voice_input"))
        .unwrap_or_else(|_| PathBuf::from(".mori/voice_input"))
}

/// 讀當前 active profile。
/// active 檔案 → USER-0N.*.md → 找不到 → fallback 用內建最小 profile。
pub fn load_active_profile() -> VoiceInputProfile {
    let dir = voice_input_dir();
    let active_name = std::fs::read_to_string(dir.join("active"))
        .unwrap_or_default()
        .trim()
        .to_string();

    if !active_name.is_empty() {
        let path = dir.join(format!("{active_name}.md"));
        if let Ok(content) = std::fs::read_to_string(&path) {
            tracing::debug!(profile = %active_name, "voice input profile loaded");
            return parse_profile(&active_name, &content);
        }
        tracing::warn!(profile = %active_name, "active profile file not found, using built-in fallback");
    }

    tracing::debug!("no active voice_input profile, using built-in fallback");
    parse_profile("FALLBACK", FALLBACK_PROFILE_MD)
}

/// Alt+N 切換時回傳的資訊（供 floating widget 顯示）。
#[derive(Debug, Clone)]
pub struct SlotSwitchInfo {
    /// 顯示名稱，例如 "朋友閒聊"
    pub profile_name: String,
    /// LLM provider 顯示名稱，例如 "groq" / "gemini"
    pub llm_provider: String,
}

impl SlotSwitchInfo {
    /// 組合成 floating label 文字，例如 "朋友閒聊 · groq"
    pub fn label(&self) -> String {
        format!("{} · {}", self.profile_name, self.llm_provider)
    }
}

/// 5K-2: 列出 voice_input 目錄裡所有 USER-*.md profile,給 tray submenu / picker UI 用。
/// 回傳 `(filename_stem, display_name)`,display_name 取檔名第二段(去 USER-XX. 前綴 + .md 後綴)。
/// 排序:有 slot prefix(USER-00 ~ USER-99)的依 slot 數字升序,其餘依檔名字典序。
pub fn list_voice_profiles() -> Vec<(String, String)> {
    let dir = voice_input_dir();
    let mut entries: Vec<(String, String)> = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flat_map(|d| d.filter_map(|e| e.ok()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("USER-") && name.ends_with(".md"))
        .map(|name| {
            let stem = name.trim_end_matches(".md").to_string();
            let display = stem.splitn(3, '.').nth(1).unwrap_or(&stem).to_string();
            (stem, display)
        })
        .collect();
    entries.sort_by(|(a, _), (b, _)| {
        // USER-NN.* → slot 數字優先;沒數字的擺後面
        let slot_a = a.strip_prefix("USER-").and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u32>().ok());
        let slot_b = b.strip_prefix("USER-").and_then(|s| s.split('.').next()).and_then(|s| s.parse::<u32>().ok());
        match (slot_a, slot_b) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });
    entries
}

/// 5K-2: 依檔名 stem(不含 .md)切到特定 profile,給 tray / picker UI 用。
/// 比 `switch_to_slot` 通用 — slot 編號之外的命名 profile 也能切。
pub fn switch_to_profile(stem: &str) -> Option<SlotSwitchInfo> {
    let dir = voice_input_dir();
    let filename = format!("{stem}.md");
    let path = dir.join(&filename);
    if !path.exists() {
        tracing::warn!(stem, "switch_to_profile: file not found");
        return None;
    }
    let _ = std::fs::write(dir.join("active"), stem);
    let profile_name = stem.splitn(3, '.').nth(1).unwrap_or(stem).to_string();
    let llm_provider = std::fs::read_to_string(&path)
        .ok()
        .map(|content| {
            let profile = parse_profile(stem, &content);
            profile.frontmatter.resolved_provider().display_name()
        })
        .unwrap_or_else(|| "default".to_string());
    tracing::info!(profile = stem, llm = %llm_provider, "voice input profile switched (by name)");
    Some(SlotSwitchInfo { profile_name, llm_provider })
}

/// Alt+N 切換時：寫 active 檔案 + 回傳顯示資訊。
pub fn switch_to_slot(n: u8) -> Option<SlotSwitchInfo> {
    let dir = voice_input_dir();
    let prefix = format!("USER-{n:02}");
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

        // 讀取 profile 以取得 LLM provider 顯示名稱
        let llm_provider = std::fs::read_to_string(dir.join(&filename))
            .ok()
            .map(|content| {
                let profile = parse_profile(&stem, &content);
                profile.frontmatter.resolved_provider().display_name()
            })
            .unwrap_or_else(|| "default".to_string());

        tracing::info!(slot = n, profile = %stem, llm = %llm_provider, "voice input profile switched");
        return Some(SlotSwitchInfo { profile_name, llm_provider });
    }

    tracing::debug!(slot = n, "no profile file found for slot");
    None
}

/// 首次啟動時建 `~/.mori/voice_input/` 目錄並寫一份 starter USER-01。
/// 冪等:檔案已存在不覆蓋。slot 0 仍走內建 FALLBACK_PROFILE_MD(極簡聽寫,
/// 不落地),slot 1 用範本讓使用者有東西可切著玩。
///
/// 為什麼預設多一份 starter:fresh install voice_input/ 目錄空,使用者
/// 按 Alt+1~9 全部 fallback,要先學 frontmatter 規則自己寫 — 上手門檻高。
/// USER-01 用「朋友閒聊」範本是因為 (a) 場景具體、(b) frontmatter 用了
/// `enable_auto_enter` / `cleanup_level` 等實用欄位,使用者改 markdown
/// 就能學會欄位用法。
pub fn ensure_voice_input_dir_initialized() {
    let dir = voice_input_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(?e, path = %dir.display(), "could not create voice_input dir");
        return;
    }
    for (filename, content) in [
        (STARTER_USER_00_FILENAME, STARTER_USER_00_MD),
        (STARTER_USER_01_FILENAME, STARTER_USER_01_MD),
        (STARTER_USER_02_FILENAME, STARTER_USER_02_MD),
        (STARTER_USER_03_FILENAME, STARTER_USER_03_MD),
        (STARTER_USER_04_FILENAME, STARTER_USER_04_MD),
        (STARTER_USER_05_FILENAME, STARTER_USER_05_MD),
        (STARTER_USER_06_FILENAME, STARTER_USER_06_MD),
    ] {
        let starter_path = dir.join(filename);
        if starter_path.exists() {
            continue;
        }
        if let Err(e) = std::fs::write(&starter_path, content) {
            tracing::warn!(?e, path = %starter_path.display(), "could not write starter");
        } else {
            tracing::info!(path = %starter_path.display(), "created starter voice profile");
        }
    }
}

// ─── Starter templates(zh + en 兩語都包進 binary)─────────────────────
//
// 跟 agent_profile.rs 同模式。fresh install 只 auto-deploy zh(維持 v0.4.0
// 行為);en 版要靠 Profiles tab「加入範本」UI 主動加。
//
// 5R-followup:USER-00 ship 一份實體檔(內容跟 FALLBACK_PROFILE_MD 一致),
// 讓 floating sprite 切 slot 0 時也有 display name 出 chip。沒這份 file
// 的話 Alt+0 切過去就只有「mode change」沒 profile 名提示。

#[derive(Debug, Clone, serde::Serialize)]
pub struct StarterTemplate {
    pub filename: &'static str,
    pub lang: &'static str,
    pub display: &'static str,
    #[serde(skip)]
    pub content: &'static str,
}

const VOICE_STARTERS: &[StarterTemplate] = &[
    // zh — 跟 v0.4.0 行為一致,fresh install auto-deploy
    StarterTemplate {
        filename: "USER-00.純文字輸入.md",
        lang: "zh",
        display: "USER-00 · 純文字輸入",
        content: include_str!("../../../examples/voice_input/USER-00.純文字輸入.md"),
    },
    StarterTemplate {
        filename: "USER-01.朋友閒聊.md",
        lang: "zh",
        display: "USER-01 · 朋友閒聊",
        content: include_str!("../../../examples/voice_input/USER-01.朋友閒聊.md"),
    },
    StarterTemplate {
        filename: "USER-02.正式信件.md",
        lang: "zh",
        display: "USER-02 · 正式信件",
        content: include_str!("../../../examples/voice_input/USER-02.正式信件.md"),
    },
    StarterTemplate {
        filename: "USER-03.LINE貼文.md",
        lang: "zh",
        display: "USER-03 · LINE 貼文",
        content: include_str!("../../../examples/voice_input/USER-03.LINE貼文.md"),
    },
    StarterTemplate {
        filename: "USER-04.不吵架溝通術.md",
        lang: "zh",
        display: "USER-04 · 不吵架溝通術",
        content: include_str!("../../../examples/voice_input/USER-04.不吵架溝通術.md"),
    },
    StarterTemplate {
        filename: "USER-05.提示詞優化.md",
        lang: "zh",
        display: "USER-05 · 提示詞優化",
        content: include_str!("../../../examples/voice_input/USER-05.提示詞優化.md"),
    },
    StarterTemplate {
        filename: "USER-06.生圖描述.md",
        lang: "zh",
        display: "USER-06 · 生圖描述",
        content: include_str!("../../../examples/voice_input/USER-06.生圖描述.md"),
    },
    // en — 不 auto-deploy,UI「加入範本」可選裝。filename 跟 zh 不同避免衝突
    StarterTemplate {
        filename: "USER-00.minimal.md",
        lang: "en",
        display: "USER-00 · minimal",
        content: include_str!("../../../examples-en/voice_input/USER-00.minimal.md"),
    },
    StarterTemplate {
        filename: "USER-01.casual-chat.md",
        lang: "en",
        display: "USER-01 · casual-chat",
        content: include_str!("../../../examples-en/voice_input/USER-01.casual-chat.md"),
    },
    StarterTemplate {
        filename: "USER-02.formal-letter.md",
        lang: "en",
        display: "USER-02 · formal-letter",
        content: include_str!("../../../examples-en/voice_input/USER-02.formal-letter.md"),
    },
    StarterTemplate {
        filename: "USER-03.line-post.md",
        lang: "en",
        display: "USER-03 · line-post",
        content: include_str!("../../../examples-en/voice_input/USER-03.line-post.md"),
    },
    StarterTemplate {
        filename: "USER-04.sweet-message.md",
        lang: "en",
        display: "USER-04 · sweet-message",
        content: include_str!("../../../examples-en/voice_input/USER-04.sweet-message.md"),
    },
    StarterTemplate {
        filename: "USER-05.prompt-optim.md",
        lang: "en",
        display: "USER-05 · prompt-optim",
        content: include_str!("../../../examples-en/voice_input/USER-05.prompt-optim.md"),
    },
];

/// 列出所有 voice starter 範本(zh + en),UI「加入範本」用。
pub fn list_voice_starters() -> Vec<StarterTemplate> {
    VOICE_STARTERS.to_vec()
}

/// 依 filename 拿 starter 內容,用於 install_starter_template Tauri command。
pub fn get_voice_starter_content(filename: &str) -> Option<&'static str> {
    VOICE_STARTERS
        .iter()
        .find(|t| t.filename == filename)
        .map(|t| t.content)
}

// Backward-compat aliases — fresh-install for-loop 用 zh 那 6 個。
const STARTER_USER_00_FILENAME: &str = VOICE_STARTERS[0].filename;
const STARTER_USER_00_MD: &str = VOICE_STARTERS[0].content;
const STARTER_USER_01_FILENAME: &str = VOICE_STARTERS[1].filename;
const STARTER_USER_01_MD: &str = VOICE_STARTERS[1].content;
const STARTER_USER_02_FILENAME: &str = VOICE_STARTERS[2].filename;
const STARTER_USER_02_MD: &str = VOICE_STARTERS[2].content;
const STARTER_USER_03_FILENAME: &str = VOICE_STARTERS[3].filename;
const STARTER_USER_03_MD: &str = VOICE_STARTERS[3].content;
const STARTER_USER_04_FILENAME: &str = VOICE_STARTERS[4].filename;
const STARTER_USER_04_MD: &str = VOICE_STARTERS[4].content;
const STARTER_USER_05_FILENAME: &str = VOICE_STARTERS[5].filename;
const STARTER_USER_05_MD: &str = VOICE_STARTERS[5].content;
const STARTER_USER_06_FILENAME: &str = VOICE_STARTERS[6].filename;
const STARTER_USER_06_MD: &str = VOICE_STARTERS[6].content;

// ─── Built-in fallback ────────────────────────────────────────────────────

/// 使用者未設任何 voice_input profile 時的內部 fallback。
/// 不寫到磁碟，只在 `load_active_profile()` 找不到檔案時臨時 parse。
const FALLBACK_PROFILE_MD: &str = r#"你是 mori 語音輸入助理。把 STT 輸出的純文字做最小幅度的繁中（台灣用語）校正：
修錯字、補標點、保留原意。只輸出處理後的純文字，不要解釋。"#;

// ─── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_profile_no_frontmatter() {
        let p = parse_profile("test", "Hello world");
        assert_eq!(p.name, "test");
        assert_eq!(p.body, "Hello world");
        assert!(p.frontmatter.enable_smart_paste); // default true
    }

    #[test]
    fn parse_profile_with_frontmatter() {
        let content = "---\nENABLE_AUTO_ENTER: true\nENABLE_SMART_PASTE: false\n---\nHello";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_auto_enter);
        assert!(!p.frontmatter.enable_smart_paste);
        assert_eq!(p.body, "Hello");
    }

    #[test]
    fn parse_profile_lowercase_enable_keys() {
        // 5N: lowercase canonical 寫法應該正常被認識(過去因 parser 只認 SCREAMING
        // 被默默忽略,所有 USER-XX profile 的 `enable_read: true` 都沒效)。
        // legacy enable_read=true → both new flags get set (compat)
        let content = "---\nenable_read: true\nenable_auto_enter: true\nenable_smart_paste: false\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_read); // legacy field still set
        assert!(p.frontmatter.enable_file_include); // compat: filled from enable_read
        assert!(p.frontmatter.enable_read_skill); // compat: filled from enable_read
        assert!(p.frontmatter.enable_auto_enter);
        assert!(!p.frontmatter.enable_smart_paste);
    }

    #[test]
    fn parse_profile_mixed_case_keys_treated_equal() {
        // 5N: case-insensitive — Enable_Read / ENABLE_read 等 weird 寫法也吃
        let content = "---\nEnable_Read: true\nENABLE_run_shell: yes\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_read); // legacy field
        assert!(p.frontmatter.enable_file_include); // compat
        assert!(p.frontmatter.enable_read_skill); // compat
        assert!(p.frontmatter.enable_run_shell);
    }

    #[test]
    fn parse_profile_mori_provider() {
        let content = "---\nprovider: ollama\ncleanup_level: minimal\n---\nbody";
        let p = parse_profile("test", content);
        assert_eq!(p.frontmatter.provider.as_deref(), Some("ollama"));
        assert_eq!(p.frontmatter.cleanup_level, Some(CleanupLevel::Minimal));
    }

    #[test]
    fn resolved_provider_named_from_provider_field() {
        let content = "---\nprovider: groq\n---\nbody";
        let p = parse_profile("test", content);
        assert!(matches!(p.frontmatter.resolved_provider(), ResolvedProvider::Named(name) if name == "groq"));
    }

    #[test]
    fn resolved_provider_default_when_no_provider() {
        let content = "---\nenable_file_include: true\n---\nbody";
        let p = parse_profile("test", content);
        assert!(matches!(p.frontmatter.resolved_provider(), ResolvedProvider::Default));
    }

    #[test]
    fn has_type_b_flags_false_by_default() {
        let fm = VoiceInputFrontmatter::default();
        assert!(!fm.has_type_b_flags());
    }

    #[test]
    fn has_type_b_flags_true_when_send_keys() {
        let content = "---\nENABLE_SEND_KEYS: true\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.has_type_b_flags());
    }

    #[test]
    fn parse_inline_string_array_basics() {
        assert_eq!(parse_inline_string_array("[a, b, c]"), vec!["a", "b", "c"]);
        assert_eq!(
            parse_inline_string_array(r#"["voice_dict", "glossary"]"#),
            vec!["voice_dict", "glossary"]
        );
        assert_eq!(parse_inline_string_array("[]"), Vec::<String>::new());
        assert_eq!(parse_inline_string_array("[ a ]"), vec!["a"]);
        // 沒 bracket 包裝也容忍(寬鬆 parse)
        assert_eq!(parse_inline_string_array("a, b"), vec!["a", "b"]);
    }

    #[test]
    fn parse_profile_inject_memory_types_inline() {
        let content =
            "---\ninject_memory_types: [voice_dict, glossary]\n---\nbody";
        let p = parse_profile("test", content);
        assert_eq!(
            p.frontmatter.inject_memory_types.as_deref(),
            Some(["voice_dict".to_string(), "glossary".to_string()].as_slice())
        );
    }

    #[test]
    fn parse_profile_inject_memory_types_empty_means_force_off() {
        let content = "---\ninject_memory_types: []\n---\nbody";
        let p = parse_profile("test", content);
        // 「明確空 list」跟「沒寫」語意不同 — Some(empty) 表示 user 想強制關掉
        assert_eq!(p.frontmatter.inject_memory_types, Some(vec![]));
    }

    #[test]
    fn parse_profile_inject_memory_types_missing_means_fallback() {
        let content = "---\nprovider: groq\n---\nbody";
        let p = parse_profile("test", content);
        // 沒這行 → None → resolve 時走 config fallback
        assert!(p.frontmatter.inject_memory_types.is_none());
    }

    #[test]
    fn resolve_inject_types_profile_some_takes_precedence() {
        // profile Some(["voice_dict"]) → 即使 config 有東西也用 profile
        let content = "---\ninject_memory_types: [voice_dict]\n---\nbody";
        let p = parse_profile("test", content);
        let resolved = resolve_inject_memory_types(&p);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0], crate::memory::MemoryType::VoiceDict);
    }

    #[test]
    fn resolve_inject_types_profile_empty_forces_off() {
        let content = "---\ninject_memory_types: []\n---\nbody";
        let p = parse_profile("test", content);
        // 即使 config.json 有設,profile Some(empty) 強制空 — 不走 fallback
        let resolved = resolve_inject_memory_types(&p);
        assert!(resolved.is_empty());
    }

    #[test]
    fn switch_to_slot_returns_display_name() {
        // 這個測試需要真實 fs，只做 unit 解析邏輯
        // 驗證 stem 拆法
        let stem = "USER-01.朋友閒聊";
        let display = stem.splitn(3, '.').nth(1).unwrap_or(stem).to_string();
        assert_eq!(display, "朋友閒聊");
    }

    // ── 新 flag 測試 ──────────────────────────────────────────────────────

    #[test]
    fn enable_file_include_default_true() {
        // voice profile 預設應 enable_file_include=true（字典 import 預設開）
        let fm = VoiceInputFrontmatter::default();
        assert!(fm.enable_file_include);
    }

    #[test]
    fn enable_read_skill_default_false() {
        // LLM 動態讀檔能力預設 off
        let fm = VoiceInputFrontmatter::default();
        assert!(!fm.enable_read_skill);
    }

    #[test]
    fn has_type_b_flags_false_when_only_file_include() {
        // enable_file_include 不是 Type B，不應觸發 agent loop
        let content = "---\nenable_file_include: true\n---\nbody";
        let p = parse_profile("test", content);
        assert!(!p.frontmatter.has_type_b_flags());
    }

    #[test]
    fn has_type_b_flags_true_when_enable_read_skill() {
        // enable_read_skill 是 Type B
        let content = "---\nenable_read_skill: true\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.has_type_b_flags());
    }

    #[test]
    fn legacy_enable_read_true_enables_both_new_flags() {
        // enable_read=true（legacy）→ compat 自動 fill 兩個新 flag
        let content = "---\nenable_read: true\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_read); // legacy field preserved
        assert!(p.frontmatter.enable_file_include); // filled by compat
        assert!(p.frontmatter.enable_read_skill); // filled by compat
    }

    #[test]
    fn new_flag_overrides_legacy_when_both_set_file_include_false() {
        // 顯式 enable_file_include: false 應覆蓋 legacy enable_read: true 的 fill
        let content = "---\nenable_read: true\nenable_file_include: false\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_read); // legacy still set
        assert!(!p.frontmatter.enable_file_include); // explicit false wins
        assert!(p.frontmatter.enable_read_skill); // not explicitly set → compat fills
    }

    #[test]
    fn new_flag_overrides_legacy_when_both_set_read_skill_false() {
        // 顯式 enable_read_skill: false 應覆蓋 legacy enable_read: true 的 fill
        let content = "---\nenable_read: true\nenable_read_skill: false\n---\nbody";
        let p = parse_profile("test", content);
        assert!(p.frontmatter.enable_read); // legacy still set
        assert!(p.frontmatter.enable_file_include); // not explicitly set → compat fills
        assert!(!p.frontmatter.enable_read_skill); // explicit false wins
        // enable_read_skill=false → not Type B
        assert!(!p.frontmatter.has_type_b_flags());
    }

    #[test]
    fn enable_read_false_does_not_override_new_flag_defaults() {
        // enable_read=false（legacy default）→ 不影響新 flag default（enable_file_include=true）
        let content = "---\nenable_read: false\n---\nbody";
        let p = parse_profile("test", content);
        // default: enable_file_include=true survives (legacy_compat only fires when enable_read=true)
        assert!(p.frontmatter.enable_file_include);
        assert!(!p.frontmatter.enable_read_skill);
    }

    #[test]
    fn new_flag_enable_file_include_explicit_false() {
        // 新 flag 顯式 false 正確解析
        let content = "---\nenable_file_include: false\n---\nbody";
        let p = parse_profile("test", content);
        assert!(!p.frontmatter.enable_file_include);
        assert!(!p.frontmatter.enable_read_skill);
        assert!(!p.frontmatter.has_type_b_flags());
    }
}
