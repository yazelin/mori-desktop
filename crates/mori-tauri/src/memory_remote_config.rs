//! 遠端記憶服務的連線設定：`~/.mori/config.json` 的 `memory_remote` 子樹。
//!
//! ```json
//! {
//!   "memory_remote": {
//!     "enabled": true,
//!     "endpoint": "http://YOUR-MEMORY-HOST:8791",
//!     "token": "<這台裝置的金鑰>",
//!     "timeout_secs": 10
//!   }
//! }
//! ```
//!
//! 全欄位可省略，預設 `enabled=false`。三欄都有值才算就緒；沒就緒就照舊用
//! annuli 或本機 Markdown。金鑰不進 `Debug`、不進 log。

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
    /// 每個請求的逾時（秒，預設 10）。
    pub timeout_secs: u64,
}

impl Default for MemoryRemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            token: String::new(),
            timeout_secs: 10,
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
        }
    }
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

        let off = write_config(
            r#"{ "memory_remote": { "enabled": false, "endpoint": "http://memory.example.invalid:8791", "token": "t" } }"#,
        );
        assert!(!MemoryRemoteConfig::load(off.path()).is_ready());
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
