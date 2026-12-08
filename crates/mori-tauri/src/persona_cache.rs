//! 人設快取：`SOUL.md` 與 `USER.md` 以遠端記憶服務為準，啟動時抓一次存在本機。
//!
//! 來源順序：這次抓到的 → 上次的快取 → 本機 vault 的 `<spirit>/identity/`。
//! 抓不到、金鑰不對、回空白時都沿用舊快取，不會把舊的洗掉。
//!
//! 只有 frontmatter 寫了 `include_persona: true` 的模式會把完整人設放進提示詞
//! （見 [`compose_agent_prompt`]）；沒開的模式提示詞跟原本逐字相同。
//!
//! 人設內容不進 log。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mori_core::memory::remote::{Persona, RemoteMemoryStore};

const SOUL_FILE: &str = "SOUL.md";
const USER_FILE: &str = "USER.md";

/// 快取資料夾：`~/.mori/cache/persona/`。找不到家目錄時回 `None`。
pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".mori").join("cache").join("persona"))
}

/// 從資料夾讀 `SOUL.md`、`USER.md`。`SOUL.md` 不在或是空白就當沒有。
fn read_persona(dir: &Path) -> Option<Persona> {
    let soul = std::fs::read_to_string(dir.join(SOUL_FILE)).ok()?;
    if soul.trim().is_empty() {
        return None;
    }
    let user = std::fs::read_to_string(dir.join(USER_FILE)).unwrap_or_default();
    Some(Persona { soul, user })
}

/// 讀上次的快取。
pub fn load(dir: &Path) -> Option<Persona> {
    read_persona(dir)
}

/// 讀本機 vault 的 `<vault_root>/<spirit>/identity/SOUL.md` 與 `USER.md`。
pub fn load_local_identity(vault_root: &Path, spirit: &str) -> Option<Persona> {
    read_persona(&vault_root.join(spirit).join("identity"))
}

/// 有快取用快取，否則用本機的。啟動時抓成功會先更新快取，
/// 所以實際順序是「遠端 → 上次快取 → 本機」。
pub fn pick_persona(cached: Option<Persona>, local: Option<Persona>) -> Option<Persona> {
    cached.or(local)
}

/// 向遠端抓人設並更新快取。
///
/// - 抓到而且 `soul` 不是空白：兩個檔都換成新的，回 `Ok(true)`。
/// - 抓到但 `soul` 是空白：不動快取，回 `Ok(false)`。
/// - 抓不到（連不上、401、403、404、500…）：不動快取，回 `Err`。
pub async fn refresh(remote: &RemoteMemoryStore, dir: &Path) -> Result<bool> {
    let persona = remote.fetch_persona().await?;
    if persona.soul.trim().is_empty() {
        return Ok(false);
    }
    write_cache(dir, &persona)?;
    Ok(true)
}

/// 先把兩個檔都寫成暫存檔，都寫成功才改名換上去；中途失敗不會留下半套。
fn write_cache(dir: &Path, persona: &Persona) -> Result<()> {
    std::fs::create_dir_all(dir).context("建立人設快取資料夾失敗")?;
    restrict_dir(dir);
    let files = [(SOUL_FILE, &persona.soul), (USER_FILE, &persona.user)];
    let mut staged = Vec::new();
    for (name, text) in files {
        let tmp = dir.join(format!(".{name}.tmp"));
        if let Err(e) = write_private(&tmp, text) {
            let _ = std::fs::remove_file(&tmp);
            for (t, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(e).context("寫人設快取暫存檔失敗");
        }
        staged.push((tmp, dir.join(name)));
    }
    for (tmp, dest) in staged {
        std::fs::rename(&tmp, &dest).context("換上新的人設快取失敗")?;
    }
    Ok(())
}

/// 快取裡有使用者的個人描述，檔案只給自己讀寫。
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

fn restrict_dir(_dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// 組模式的系統提示詞。
///
/// 開關開而且有人設：依序是 `SOUL.md`、`USER.md`（有內容才放）、分隔線、
/// 模式原本的工作說明、分隔線、情境。
/// 開關沒開或沒有人設：`body`、分隔線、情境，跟加這個功能之前逐字相同。
pub fn compose_agent_prompt(
    persona: Option<&Persona>,
    include_persona: bool,
    body: &str,
    context_section: &str,
) -> String {
    let base = format!("{}\n\n---\n\n{}", body, context_section);
    let Some(p) = persona.filter(|p| include_persona && !p.soul.trim().is_empty()) else {
        return base;
    };
    let mut out = String::with_capacity(base.len() + p.soul.len() + p.user.len() + 16);
    out.push_str(p.soul.trim_end());
    out.push_str("\n\n");
    if !p.user.trim().is_empty() {
        out.push_str(p.user.trim_end());
        out.push_str("\n\n");
    }
    out.push_str("---\n\n");
    out.push_str(&base);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mori_core::memory::remote::RemoteMemoryConfig;
    use serde_json::json;
    use std::time::Duration;
    use tempfile::tempdir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 測試資料全部捏造。
    const SOUL: &str = "# 虛構的靈\n說話簡短，喜歡森林。";
    const USER: &str = "# 虛構的使用者\n早上喝茶。";

    fn remote_for(uri: String) -> RemoteMemoryStore {
        RemoteMemoryStore::new(RemoteMemoryConfig {
            endpoint: uri,
            token: "test-token-not-real".into(),
            timeout: Duration::from_secs(2),
        })
        .unwrap()
    }

    async fn persona_server(status: u16, body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/persona"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    fn persona(soul: &str, user: &str) -> Persona {
        Persona { soul: soul.into(), user: user.into() }
    }

    fn seed_old_cache(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SOUL.md"), "舊的人設").unwrap();
        std::fs::write(dir.join("USER.md"), "舊的使用者").unwrap();
    }

    fn assert_old_cache(dir: &Path) {
        assert_eq!(load(dir), Some(persona("舊的人設", "舊的使用者")));
    }

    #[tokio::test]
    async fn refresh_writes_both_files_on_success() {
        let server = persona_server(200, json!({ "soul": SOUL, "user": USER, "sha256": "00" })).await;
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("cache").join("persona");

        assert!(refresh(&remote_for(server.uri()), &dir).await.unwrap());

        assert_eq!(std::fs::read_to_string(dir.join("SOUL.md")).unwrap(), SOUL);
        assert_eq!(std::fs::read_to_string(dir.join("USER.md")).unwrap(), USER);
        assert_eq!(load(&dir), Some(persona(SOUL, USER)));
        // 沒有留下暫存檔
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[tokio::test]
    async fn refresh_overwrites_old_cache_on_success() {
        let server = persona_server(200, json!({ "soul": SOUL, "user": "", "sha256": "00" })).await;
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());
        assert!(refresh(&remote_for(server.uri()), tmp.path()).await.unwrap());
        // 伺服器這次不給 USER：舊的 USER 也要跟著清掉，不能留著過期的
        assert_eq!(load(tmp.path()), Some(persona(SOUL, "")));
    }

    #[tokio::test]
    async fn refresh_keeps_old_cache_on_unreachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());

        assert!(refresh(&remote_for(uri), tmp.path()).await.is_err());
        assert_old_cache(tmp.path());
    }

    #[tokio::test]
    async fn refresh_keeps_old_cache_on_401() {
        let server = persona_server(401, json!({ "error": "金鑰不對" })).await;
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());

        assert!(refresh(&remote_for(server.uri()), tmp.path()).await.is_err());
        assert_old_cache(tmp.path());
    }

    #[tokio::test]
    async fn refresh_keeps_old_cache_on_404_and_500() {
        for status in [404u16, 500] {
            let server = persona_server(status, json!({ "error": "還沒有人設" })).await;
            let tmp = tempdir().unwrap();
            seed_old_cache(tmp.path());
            assert!(refresh(&remote_for(server.uri()), tmp.path()).await.is_err());
            assert_old_cache(tmp.path());
        }
    }

    #[tokio::test]
    async fn refresh_ignores_blank_soul() {
        for blank in ["", "  \n\t"] {
            let server = persona_server(200, json!({ "soul": blank, "user": USER, "sha256": "00" })).await;
            let tmp = tempdir().unwrap();
            seed_old_cache(tmp.path());
            assert!(!refresh(&remote_for(server.uri()), tmp.path()).await.unwrap());
            assert_old_cache(tmp.path());
        }
    }

    #[test]
    fn load_treats_blank_soul_as_missing() {
        let tmp = tempdir().unwrap();
        assert_eq!(load(tmp.path()), None);
        std::fs::write(tmp.path().join("SOUL.md"), "  \n").unwrap();
        std::fs::write(tmp.path().join("USER.md"), USER).unwrap();
        assert_eq!(load(tmp.path()), None);
        // 只有 SOUL 沒有 USER：算有
        std::fs::write(tmp.path().join("SOUL.md"), SOUL).unwrap();
        std::fs::remove_file(tmp.path().join("USER.md")).unwrap();
        assert_eq!(load(tmp.path()), Some(persona(SOUL, "")));
    }

    #[test]
    fn pick_persona_prefers_cache() {
        let picked = pick_persona(Some(persona("快取的", "甲")), Some(persona("本機的", "乙")));
        assert_eq!(picked, Some(persona("快取的", "甲")));
    }

    #[test]
    fn pick_persona_falls_back_to_local_identity() {
        let tmp = tempdir().unwrap();
        let identity = tmp.path().join("mori").join("identity");
        std::fs::create_dir_all(&identity).unwrap();
        std::fs::write(identity.join("SOUL.md"), SOUL).unwrap();
        std::fs::write(identity.join("USER.md"), USER).unwrap();

        let local = load_local_identity(tmp.path(), "mori");
        assert_eq!(local, Some(persona(SOUL, USER)));
        assert_eq!(pick_persona(None, local), Some(persona(SOUL, USER)));
    }

    #[test]
    fn pick_persona_none_when_both_missing() {
        let tmp = tempdir().unwrap();
        assert_eq!(load_local_identity(tmp.path(), "mori"), None);
        assert_eq!(pick_persona(None, None), None);
    }

    #[test]
    fn compose_puts_soul_then_user_before_body() {
        let p = persona(SOUL, USER);
        let out = compose_agent_prompt(Some(&p), true, "模式的工作說明", "## 現在的情境");
        assert_eq!(
            out,
            format!("{SOUL}\n\n{USER}\n\n---\n\n模式的工作說明\n\n---\n\n## 現在的情境")
        );
        let (soul_at, user_at, body_at, ctx_at) = (
            out.find(SOUL).unwrap(),
            out.find(USER).unwrap(),
            out.find("模式的工作說明").unwrap(),
            out.find("## 現在的情境").unwrap(),
        );
        assert!(soul_at < user_at && user_at < body_at && body_at < ctx_at);

        // 沒有 USER 時不留空段
        let only_soul = persona(SOUL, "  ");
        assert_eq!(
            compose_agent_prompt(Some(&only_soul), true, "內文", "情境"),
            format!("{SOUL}\n\n---\n\n內文\n\n---\n\n情境")
        );
    }

    #[test]
    fn compose_without_flag_matches_current_output() {
        let p = persona(SOUL, USER);
        for (body, ctx) in [
            ("你是專業翻譯。\n\n- 不解釋", "## 情境\n剪貼簿：某段文字"),
            ("", ""),
            ("  前後有空白\n", "\n情境\n"),
        ] {
            let current = format!("{}\n\n---\n\n{}", body, ctx);
            assert_eq!(compose_agent_prompt(Some(&p), false, body, ctx), current);
            assert_eq!(compose_agent_prompt(None, false, body, ctx), current);
        }
    }

    #[test]
    fn compose_with_flag_but_no_persona_matches_current_output() {
        let (body, ctx) = ("模式的工作說明", "## 現在的情境");
        let current = format!("{}\n\n---\n\n{}", body, ctx);
        assert_eq!(compose_agent_prompt(None, true, body, ctx), current);
        // 人設是空白也當沒有
        let blank = persona(" \n", USER);
        assert_eq!(compose_agent_prompt(Some(&blank), true, body, ctx), current);
    }

    #[test]
    fn persona_cache_dir_is_under_dot_mori() {
        if let Some(dir) = cache_dir() {
            assert!(dir.ends_with(Path::new(".mori").join("cache").join("persona")));
        }
    }
}
