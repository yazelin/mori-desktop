//! 遠端記憶服務的連線設定：`~/.mori/config.json` 的 `memory_remote` 子樹。
//!
//! ```json
//! {
//!   "memory_remote": {
//!     "enabled": true,
//!     "endpoint": "http://YOUR-MEMORY-HOST:8791",
//!     "token": "<這台裝置的金鑰>",
//!     "timeout_secs": 10,
//!     "read_timeout_secs": 3,
//!     "log_episodes": false
//!   }
//! }
//! ```
//!
//! 全欄位可省略，預設 `enabled=false`。三欄都有值才算就緒；沒就緒就照舊用
//! annuli 或本機 Markdown。金鑰不進 `Debug`、不進 log。
//!
//! - `timeout_secs`：寫入類請求的逾時（預設 10 秒）。
//! - `read_timeout_secs`：讀取類請求的逾時（預設 3 秒）。每個 agent 回合前都會讀一次索引，
//!   伺服器慢時最多卡這麼久就退回本機索引。
//! - `log_episodes`：預設 `false`。打開後，**帶人設的對話模式**每一輪會把「你說的話（逐字稿）」
//!   與「Mori 的回應」上傳到記憶服務（各最多 2000 字），只在遠端在線上時送。
//!   逐字稿可能包含你選取的文字或剪貼簿內容。
//!
//! 安全注意事項：
//! - `config.json` 含這台裝置的金鑰。在 Unix 上存設定時，只要裡面有金鑰，檔案就寫成只有自己
//!   能讀寫（0600）。Windows 沒有另外收緊權限，沿用使用者資料夾的預設存取控制。
//! - `endpoint` 可以寫 `http://`，但金鑰與記憶內容會以明文送出；`http` 只建議用在本機或
//!   已加密的私有網路，跨網路請用 `https://`。
//! - 設定頁讀設定檔時會把整份 `config.json` 交給前端（既有做法，annuli 的金鑰一樣）。

use mori_core::memory::remote::RemoteMemoryConfig;
use serde::Deserialize;
use std::fmt;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct MemoryRemoteConfig {
    /// 預設 `false`。
    pub enabled: bool,
    /// 記憶服務的位址，例如 `http://YOUR-MEMORY-HOST:8791`。
    pub endpoint: String,
    /// 這台裝置的金鑰。
    pub token: String,
    /// 寫入類請求的逾時（秒，預設 10）。
    pub timeout_secs: u64,
    /// 讀取類請求的逾時（秒，預設 3）。
    pub read_timeout_secs: u64,
    /// 要不要上傳對話紀錄（預設 `false`）。見模組說明。
    pub log_episodes: bool,
}

impl Default for MemoryRemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            token: String::new(),
            timeout_secs: 10,
            read_timeout_secs: 3,
            log_episodes: false,
        }
    }
}

impl fmt::Debug for MemoryRemoteConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryRemoteConfig")
            .field("enabled", &self.enabled)
            .field("endpoint", &self.endpoint)
            .field("token", &if self.token.is_empty() { "<空>" } else { "<已隱藏>" })
            .field("timeout_secs", &self.timeout_secs)
            .field("read_timeout_secs", &self.read_timeout_secs)
            .field("log_episodes", &self.log_episodes)
            .finish()
    }
}

impl MemoryRemoteConfig {
    /// 讀 `memory_remote` 子樹。檔案不在、JSON 壞掉、沒有這個子樹、欄位型別不對，
    /// 一律回預設（`enabled=false`）。
    pub fn load(config_path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(config_path) else {
            return Self::default();
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self::default();
        };
        let Some(sub) = json.get("memory_remote") else {
            return Self::default();
        };
        match serde_json::from_value::<Self>(sub.clone()) {
            Ok(cfg) => cfg,
            Err(_) => {
                // 不印解析錯誤的內容：裡面可能帶到金鑰
                tracing::warn!("memory_remote 設定格式不對，當成沒開");
                Self::default()
            }
        }
    }

    /// `enabled` 而且位址、金鑰都有值。
    pub fn is_ready(&self) -> bool {
        self.enabled && !self.endpoint.trim().is_empty() && !self.token.trim().is_empty()
    }

    pub fn to_remote_config(&self) -> RemoteMemoryConfig {
        RemoteMemoryConfig {
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            timeout: Duration::from_secs(self.timeout_secs.max(1)),
            read_timeout: Duration::from_secs(self.read_timeout_secs.max(1)),
        }
    }
}

/// 寫 `config.json`。內容裡有遠端記憶的金鑰（`memory_remote.token` 非空）時，
/// 在 Unix 上寫成 0600（只有自己能讀寫）；沒有金鑰時行為跟原本的 `std::fs::write` 一樣。
/// Windows 沒有收緊。
pub fn write_config_file(path: &Path, text: &str) -> std::io::Result<()> {
    if !config_has_token(text) {
        return std::fs::write(path, text);
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // 先確定權限，再寫內容：舊檔也一樣（舊檔可能是 0644）
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.set_len(0)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
}

/// `memory_remote.token` 有沒有值。JSON 讀不懂就當沒有（呼叫端本來就先驗過 JSON）。
fn config_has_token(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| {
            v.get("memory_remote")
                .and_then(|m| m.get("token"))
                .and_then(|t| t.as_str())
                .map(|t| !t.trim().is_empty())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_config(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    #[test]
    fn missing_subtree_is_disabled() {
        let f = write_config(r#"{ "provider": "groq" }"#);
        let cfg = MemoryRemoteConfig::load(f.path());
        assert!(!cfg.enabled);
        assert!(!cfg.is_ready());
        assert_eq!(cfg.timeout_secs, 10);
        // 檔案不在、JSON 壞掉也一樣
        assert!(!MemoryRemoteConfig::load(Path::new("/nonexistent/mori-config.json")).is_ready());
        let bad = write_config("not json {");
        assert!(!MemoryRemoteConfig::load(bad.path()).is_ready());
    }

    #[test]
    fn enabled_without_token_is_not_ready() {
        let f = write_config(
            r#"{ "memory_remote": { "enabled": true, "endpoint": "http://memory.example.invalid:8791" } }"#,
        );
        let cfg = MemoryRemoteConfig::load(f.path());
        assert!(cfg.enabled);
        assert!(!cfg.is_ready());

        let blank = write_config(
            r#"{ "memory_remote": { "enabled": true, "endpoint": "http://memory.example.invalid:8791", "token": "  " } }"#,
        );
        assert!(!MemoryRemoteConfig::load(blank.path()).is_ready());
    }

    #[test]
    fn full_config_is_ready_and_ignores_unknown_fields() {
        let f = write_config(
            r#"{ "memory_remote": { "enabled": true, "endpoint": "http://memory.example.invalid:8791",
                 "token": "test-token-not-real", "timeout_secs": 3, "device": "test-laptop" } }"#,
        );
        let cfg = MemoryRemoteConfig::load(f.path());
        assert!(cfg.is_ready());
        let rc = cfg.to_remote_config();
        assert_eq!(rc.endpoint, "http://memory.example.invalid:8791");
        assert_eq!(rc.timeout, Duration::from_secs(3));
        // 沒寫的欄位用預設：讀取 3 秒、不上傳對話紀錄
        assert_eq!(rc.read_timeout, Duration::from_secs(3));
        assert!(!cfg.log_episodes);

        let off = write_config(
            r#"{ "memory_remote": { "enabled": false, "endpoint": "http://memory.example.invalid:8791", "token": "t" } }"#,
        );
        assert!(!MemoryRemoteConfig::load(off.path()).is_ready());
    }

    #[test]
    fn timeouts_and_log_episodes_are_configurable() {
        let f = write_config(
            r#"{ "memory_remote": { "enabled": true, "endpoint": "http://memory.example.invalid:8791",
                 "token": "t", "timeout_secs": 20, "read_timeout_secs": 1, "log_episodes": true } }"#,
        );
        let cfg = MemoryRemoteConfig::load(f.path());
        assert!(cfg.log_episodes);
        let rc = cfg.to_remote_config();
        assert_eq!(rc.timeout, Duration::from_secs(20));
        assert_eq!(rc.read_timeout, Duration::from_secs(1));
        assert_eq!(MemoryRemoteConfig::default().read_timeout_secs, 3);
        assert!(!MemoryRemoteConfig::default().log_episodes);
    }

    #[cfg(unix)]
    #[test]
    fn config_with_token_is_written_0600_even_over_an_open_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let with_token = r#"{ "memory_remote": { "token": "test-token-not-real" } }"#;

        // 新檔
        write_config_file(&path, with_token).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), with_token);

        // 本來就是 0644 的舊檔：寫完要收緊，而且內容是新的（不能殘留舊內容）
        std::fs::write(&path, "x".repeat(500)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_config_file(&path, with_token).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), with_token);
    }

    #[cfg(unix)]
    #[test]
    fn config_without_token_is_written_like_before() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for text in [
            r#"{ "provider": "groq" }"#,
            r#"{ "memory_remote": { "enabled": false, "token": "" } }"#,
            r#"{ "memory_remote": { "token": "  " } }"#,
        ] {
            let path = dir.path().join("config.json");
            let _ = std::fs::remove_file(&path);
            write_config_file(&path, text).unwrap();
            // 跟 std::fs::write 一樣：依 umask，不強制 0600
            let plain = dir.path().join("plain.json");
            let _ = std::fs::remove_file(&plain);
            std::fs::write(&plain, text).unwrap();
            assert_eq!(mode(&path), mode(&plain), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        // 舊檔的權限也不動
        let path = dir.path().join("keep.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_config_file(&path, r#"{ "a": 1 }"#).unwrap();
        assert_eq!(mode(&path), 0o644);
    }

    #[test]
    fn wrong_field_type_is_disabled() {
        let f = write_config(r#"{ "memory_remote": { "enabled": "yes" } }"#);
        assert!(!MemoryRemoteConfig::load(f.path()).enabled);
    }

    #[test]
    fn memory_remote_debug_hides_token() {
        let cfg = MemoryRemoteConfig {
            enabled: true,
            endpoint: "http://memory.example.invalid:8791".into(),
            token: "test-token-not-real".into(),
            timeout_secs: 10,
            read_timeout_secs: 3,
            log_episodes: false,
        };
        assert!(!format!("{cfg:?}").contains("test-token-not-real"));
    }

    /// 公開 repo 的設定範例只能放佔位字，不能有私人位址或真的金鑰。
    #[test]
    fn config_example_has_no_private_address() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config.example.json"
        ))
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let sub = json.get("memory_remote").expect("範例要有 memory_remote 區塊");
        assert_eq!(sub["enabled"], false);
        assert_eq!(sub["endpoint"], "http://YOUR-MEMORY-HOST:8791");
        assert_eq!(sub["token"], "");
        // 整份範例都不該出現私人網段（字串在執行時才組起來，原始碼裡不留這些字樣）
        let private_prefixes = [
            format!("{}.{}.", 192, 168),
            format!("//{}.", 10),
            format!("{}.{}.", 172, 16),
        ];
        for p in &private_prefixes {
            assert!(!text.contains(p.as_str()), "config.example.json 出現私人網段");
        }
        // 共用位址空間那一段（常見的私人疊加網路位址）
        for second in 64..=127 {
            assert!(!text.contains(&format!("{}.{}.", 100, second)));
        }
        // 範例的預設值不能是就緒狀態
        let cfg: MemoryRemoteConfig = serde_json::from_value(sub.clone()).unwrap();
        assert!(!cfg.is_ready());
    }
}
