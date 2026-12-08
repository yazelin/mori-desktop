//! 人設快取：`SOUL.md` 與 `USER.md` 以遠端記憶服務為準，啟動時與恢復上線時抓、存在本機。
//!
//! 快取是**單一檔案** `persona.json`（兩份文字放在一起），用「寫暫存檔再改名」整個換掉，
//! 所以不會有 SOUL 是新的、USER 是舊的這種新舊混搭；寫失敗會把暫存檔刪掉，不留殘檔。
//!
//! 來源順序（只在 `memory_remote` 啟用時）：這次抓到的 → 上次的快取 → 本機 vault 的
//! `<spirit>/identity/`。`memory_remote` 沒啟用（或後來關掉）就完全不看快取，只用本機 vault，
//! 免得過期的遠端人設蓋過本機的 SOUL.md。
//! 抓不到、金鑰不對、回空白時都沿用舊快取，不會把舊的洗掉。
//!
//! 只有 frontmatter 寫了 `include_persona: true` 的模式會把完整人設放進提示詞
//! （見 [`compose_agent_prompt`]）；沒開的模式提示詞跟原本逐字相同。
//!
//! 人設內容不進 log。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use mori_core::memory::fallback::ProbeBackoff;
use mori_core::memory::remote::{Persona, RemoteMemoryStore};

const SOUL_FILE: &str = "SOUL.md";
const USER_FILE: &str = "USER.md";
/// 快取檔名（只放在快取資料夾；本機 vault 的 identity/ 仍是 SOUL.md、USER.md 兩個檔）。
const CACHE_FILE: &str = "persona.json";

/// 快取資料夾：`~/.mori/cache/persona/`。找不到家目錄時回 `None`。
pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".mori").join("cache").join("persona"))
}

/// 從資料夾讀 `SOUL.md`、`USER.md`（本機 vault 的 identity/）。`SOUL.md` 不在或是空白就當沒有。
fn read_persona(dir: &Path) -> Option<Persona> {
    let soul = std::fs::read_to_string(dir.join(SOUL_FILE)).ok()?;
    if soul.trim().is_empty() {
        return None;
    }
    let user = std::fs::read_to_string(dir.join(USER_FILE)).unwrap_or_default();
    Some(Persona { soul, user })
}

/// 讀上次的快取。檔案不在、壞掉、`soul` 是空白都當沒有。
pub fn load(dir: &Path) -> Option<Persona> {
    let text = std::fs::read_to_string(dir.join(CACHE_FILE)).ok()?;
    let p: Persona = serde_json::from_str(&text).ok()?;
    if p.soul.trim().is_empty() {
        return None;
    }
    Some(p)
}

/// 讀本機 vault 的 `<vault_root>/<spirit>/identity/SOUL.md` 與 `USER.md`。
pub fn load_local_identity(vault_root: &Path, spirit: &str) -> Option<Persona> {
    read_persona(&vault_root.join(spirit).join("identity"))
}

/// 有快取用快取，否則用本機的。抓成功會先更新快取，
/// 所以實際順序是「遠端 → 上次快取 → 本機」。
pub fn pick_persona(cached: Option<Persona>, local: Option<Persona>) -> Option<Persona> {
    cached.or(local)
}

/// 這一輪該用哪份人設。`remote_enabled` 是 `memory_remote` 有沒有啟用：
/// 沒啟用就一律用本機 vault 的，不看快取（關掉遠端後，舊快取不能蓋過本機的 SOUL.md）。
pub fn resolve_persona(
    remote_enabled: bool,
    cache_dir: Option<&Path>,
    vault_root: Option<&Path>,
    spirit: &str,
) -> Option<Persona> {
    let cached = if remote_enabled {
        cache_dir.and_then(load)
    } else {
        None
    };
    let local = vault_root.and_then(|root| load_local_identity(root, spirit));
    pick_persona(cached, local)
}

/// 一次背景刷新的結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRun {
    /// 已經有一個刷新在跑，這次沒開。
    Skipped,
    /// 伺服器有回應（不論有沒有更新到快取），結束。
    Answered,
    /// 試滿次數都抓不到。
    GaveUp,
    /// 遠端離線了，不再打 `/persona`；恢復上線時會由呼叫端重新觸發。
    Offline,
    /// 程式關閉，被取消。
    Cancelled,
}

/// 背景人設刷新：同一時間最多跑一個（single-flight），可以取消（程式關閉時），離線時不再重試。
pub struct PersonaRefresher {
    running: std::sync::atomic::AtomicBool,
    cancel: tokio::sync::watch::Sender<bool>,
}

impl Default for PersonaRefresher {
    fn default() -> Self {
        Self::new()
    }
}

impl PersonaRefresher {
    pub fn new() -> Self {
        let (cancel, _) = tokio::sync::watch::channel(false);
        Self { running: std::sync::atomic::AtomicBool::new(false), cancel }
    }

    /// 取消所有刷新（程式關閉時呼叫）。取消後再開的刷新會直接回 `Cancelled`。
    pub fn cancel(&self) {
        // send_replace：沒有任何接收端（沒有刷新在跑）時也會更新值，之後再開的刷新才會直接 Cancelled
        self.cancel.send_replace(true);
    }

    /// 抓人設；只有「抓不到」（連不上、401、403、404、500…）才重試，伺服器有回（含回空白）就停。
    /// 間隔用 [`ProbeBackoff`]（30 秒起、加倍），最多試 `max_attempts` 次。
    /// 每次重試前會看 `is_online`：離線就停（不在離線時一直打 `/persona`）。
    /// 已經有一個在跑就直接回 `Skipped`。睡眠由呼叫端注入（測試用）。
    pub async fn run<S, Fut, O>(
        &self,
        remote: &RemoteMemoryStore,
        dir: &Path,
        max_attempts: usize,
        mut backoff: ProbeBackoff,
        mut sleep: S,
        is_online: O,
    ) -> RefreshRun
    where
        S: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = ()>,
        O: Fn() -> bool,
    {
        use std::sync::atomic::Ordering;
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return RefreshRun::Skipped;
        }
        struct Guard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = Guard(&self.running);
        // 只有拿到「正在跑」的旗標才清殘檔，不會刪到另一個刷新正在寫的暫存檔
        cleanup_stale(dir);

        let mut cancelled = self.cancel.subscribe();
        for attempt in 0..max_attempts {
            if *cancelled.borrow() {
                return RefreshRun::Cancelled;
            }
            match refresh(remote, dir).await {
                Ok(true) => {
                    tracing::info!("persona cache refreshed");
                    return RefreshRun::Answered;
                }
                Ok(false) => {
                    tracing::warn!("persona fetch 回空白，沿用舊快取");
                    return RefreshRun::Answered;
                }
                Err(_) => {
                    // 只記有失敗，不印錯誤細節
                    tracing::warn!(attempt, "persona fetch 失敗，沿用舊快取，稍後再試");
                    if attempt + 1 >= max_attempts {
                        break;
                    }
                    if !is_online() {
                        return RefreshRun::Offline;
                    }
                    let wait = backoff.after_failure();
                    tokio::select! {
                        _ = sleep(wait) => {}
                        _ = cancelled.wait_for(|c| *c) => return RefreshRun::Cancelled,
                    }
                }
            }
        }
        RefreshRun::GaveUp
    }
}

/// 清掉快取資料夾裡的殘檔：當機留下的暫存檔，以及舊格式的 `SOUL.md`、`USER.md`
/// （裡面是使用者的描述，現在的快取只用 `persona.json`）。資料夾不存在就什麼都不做。
pub fn cleanup_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_tmp = name.starts_with(&format!(".{CACHE_FILE}.")) && name.ends_with(".tmp");
        if is_tmp || name == SOUL_FILE || name == USER_FILE {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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

/// 暫存檔路徑：檔名含 pid 與遞增序號，每次不同。
/// 兩個刷新重疊時才不會把對方寫到一半的檔案換上去。
fn tmp_path(dir: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!(".{CACHE_FILE}.{}.{seq}.tmp", std::process::id()))
}

/// 把兩份文字合成一個 JSON 寫到暫存檔，成功才改名換上去（同一個資料夾內的改名是整個換）。
/// 任何一步失敗都把暫存檔刪掉，舊的快取原封不動。
fn write_cache(dir: &Path, persona: &Persona) -> Result<()> {
    write_cache_with(dir, persona, |from, to| std::fs::rename(from, to))
}

/// 同 [`write_cache`]，改名那一步由呼叫端注入（測試用，模擬改名失敗）。
fn write_cache_with<R>(dir: &Path, persona: &Persona, rename: R) -> Result<()>
where
    R: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    std::fs::create_dir_all(dir).context("建立人設快取資料夾失敗")?;
    restrict_dir(dir);
    let tmp = tmp_path(dir);
    let dest = dir.join(CACHE_FILE);
    let json = serde_json::to_string(persona).context("人設轉 JSON 失敗")?;
    let result = write_private(&tmp, &json)
        .context("寫人設快取暫存檔失敗")
        .and_then(|_| rename(&tmp, &dest).context("換上新的人設快取失敗"));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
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
            read_timeout: Duration::from_secs(2),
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
        write_cache(dir, &persona("舊的人設", "舊的使用者")).unwrap();
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn assert_old_cache(dir: &Path) {
        assert_eq!(load(dir), Some(persona("舊的人設", "舊的使用者")));
    }

    #[tokio::test]
    async fn refresh_writes_one_cache_file_on_success() {
        let server = persona_server(200, json!({ "soul": SOUL, "user": USER, "sha256": "00" })).await;
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("cache").join("persona");

        assert!(refresh(&remote_for(server.uri()), &dir).await.unwrap());

        assert_eq!(load(&dir), Some(persona(SOUL, USER)));
        // 只有一個檔，沒有留下暫存檔
        assert_eq!(file_names(&dir), ["persona.json"]);
    }

    #[test]
    fn failed_write_leaves_old_cache_and_no_tmp_file() {
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());
        // 讓「改名」失敗：目的地換成一個非空資料夾
        std::fs::remove_file(tmp.path().join("persona.json")).unwrap();
        std::fs::create_dir_all(tmp.path().join("persona.json").join("x")).unwrap();

        assert!(write_cache(tmp.path(), &persona(SOUL, USER)).is_err());
        assert_eq!(file_names(tmp.path()), ["persona.json"], "暫存檔要被清掉");

        // 快取資料夾的位置被一般檔案佔住：寫不進去，也不留殘檔
        let tmp2 = tempdir().unwrap();
        let blocked = tmp2.path().join("persona");
        std::fs::write(&blocked, "x").unwrap();
        assert!(write_cache(&blocked, &persona(SOUL, USER)).is_err());
        assert_eq!(file_names(tmp2.path()), ["persona"]);
    }

    /// 「寫暫存檔、整個換」：寫到一半（改名那一步）失敗時，舊檔仍然完整，
    /// 新內容已經完整寫在暫存檔裡（所以換上去是一步完成），而且不留殘檔。
    /// （改名那一步用 `write_cache_with` 注入失敗。）
    #[test]
    fn failed_swap_keeps_old_cache_complete() {
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());
        let mut seen_tmp_json = None;
        let err = write_cache_with(tmp.path(), &persona(SOUL, USER), |from, _to| {
            seen_tmp_json = Some(std::fs::read_to_string(from).unwrap());
            Err(std::io::Error::other("模擬改名失敗"))
        });
        assert!(err.is_err());
        let v: serde_json::Value = serde_json::from_str(&seen_tmp_json.unwrap()).unwrap();
        assert_eq!((v["soul"].as_str(), v["user"].as_str()), (Some(SOUL), Some(USER)));
        assert_old_cache(tmp.path());
        assert_eq!(file_names(tmp.path()), ["persona.json"]);
    }

    #[test]
    fn tmp_paths_differ_every_time() {
        let d = Path::new("/x");
        let (a, b) = (tmp_path(d), tmp_path(d));
        assert_ne!(a, b);
        assert!(a.file_name().unwrap().to_string_lossy().contains(&std::process::id().to_string()));
    }

    #[test]
    fn cleanup_removes_stale_tmp_and_legacy_files_only() {
        let tmp = tempdir().unwrap();
        seed_old_cache(tmp.path());
        std::fs::write(tmp.path().join(".persona.json.123.4.tmp"), "半套").unwrap();
        std::fs::write(tmp.path().join("SOUL.md"), "舊格式").unwrap();
        std::fs::write(tmp.path().join("USER.md"), "舊格式").unwrap();
        std::fs::write(tmp.path().join("other.txt"), "別人的檔案").unwrap();
        // 名字像殘檔的目錄、不相關的目錄都不動
        std::fs::create_dir_all(tmp.path().join(".persona.json.9.9.tmp")).unwrap();
        std::fs::create_dir_all(tmp.path().join("SOUL.md.d")).unwrap();
        cleanup_stale(tmp.path());
        assert_eq!(
            file_names(tmp.path()),
            [".persona.json.9.9.tmp", "SOUL.md.d", "other.txt", "persona.json"]
        );
        assert_old_cache(tmp.path());
        // 資料夾不存在：不出錯
        cleanup_stale(&tmp.path().join("不存在"));
    }

    #[cfg(unix)]
    #[test]
    fn cache_dir_and_file_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("persona");
        write_cache(&dir, &persona(SOUL, USER)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("persona.json")), 0o600);
        // 覆寫既有的快取後權限不變
        write_cache(&dir, &persona("新的", "")).unwrap();
        assert_eq!(mode(&dir.join("persona.json")), 0o600);
    }

    /// 沒有刷新在跑時取消：之後再開的刷新直接回 Cancelled，不打伺服器。
    #[tokio::test]
    async fn cancel_without_running_refresh_still_sticks() {
        let server = persona_server(200, json!({ "soul": SOUL, "user": USER })).await;
        let tmp = tempdir().unwrap();
        let refresher = PersonaRefresher::new();
        refresher.cancel();
        let out = refresher
            .run(&remote_for(server.uri()), tmp.path(), 3, backoff(), |_| async {}, || true)
            .await;
        assert_eq!(out, RefreshRun::Cancelled);
        assert_eq!(persona_hits(&server).await, 0);
    }

    fn backoff() -> ProbeBackoff {
        ProbeBackoff::new(Duration::from_secs(30), Duration::from_secs(600))
    }

    /// 啟動時 /persona 失敗（但服務還在線上）：之後會自己再抓，不用等重啟。
    #[tokio::test]
    async fn refresh_retries_until_server_answers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/persona"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({ "error": "x" })))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/persona"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "soul": SOUL, "user": USER })))
            .mount(&server)
            .await;
        let tmp = tempdir().unwrap();
        let slept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec = slept.clone();
        let out = PersonaRefresher::new()
            .run(
                &remote_for(server.uri()),
                tmp.path(),
                5,
                backoff(),
                move |d: Duration| {
                    let rec = rec.clone();
                    async move { rec.lock().unwrap().push(d.as_secs()) }
                },
                || true,
            )
            .await;
        assert_eq!(out, RefreshRun::Answered);
        assert_eq!(*slept.lock().unwrap(), vec![30, 60]);
        assert_eq!(load(tmp.path()), Some(persona(SOUL, USER)));

        // 一直失敗：試滿次數就放棄，不無限重試
        let dead = persona_server(500, json!({ "error": "x" })).await;
        let tmp2 = tempdir().unwrap();
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        let out = PersonaRefresher::new()
            .run(&remote_for(dead.uri()), tmp2.path(), 3, backoff(), move |_| {
                n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {}
            }, || true)
            .await;
        assert_eq!(out, RefreshRun::GaveUp);
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    async fn persona_hits(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/persona").count()
    }

    /// 同一時間最多一個刷新在跑：第一個卡在重試的睡眠時，第二個直接 Skipped（不打伺服器）；
    /// 第一個結束後才能再開。
    #[tokio::test]
    async fn only_one_refresh_runs_at_a_time() {
        let server = persona_server(500, json!({ "error": "x" })).await;
        let tmp = tempdir().unwrap();
        let refresher = std::sync::Arc::new(PersonaRefresher::new());
        let remote = std::sync::Arc::new(remote_for(server.uri()));
        let dir = tmp.path().to_path_buf();

        let (r1, remote1, dir1) = (refresher.clone(), remote.clone(), dir.clone());
        let first = tokio::spawn(async move {
            // 睡眠永遠不結束：模擬「第一輪失敗、正在等下一次重試」
            r1.run(&remote1, &dir1, 5, backoff(), |_| std::future::pending::<()>(), || true).await
        });
        // 等第一個確實打過一次 /persona 並進入睡眠
        tokio::time::timeout(Duration::from_secs(5), async {
            while persona_hits(&server).await < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let second = refresher
            .run(&remote, &dir, 5, backoff(), |_| async {}, || true)
            .await;
        assert_eq!(second, RefreshRun::Skipped);
        assert_eq!(persona_hits(&server).await, 1, "第二個沒有打伺服器");

        // 取消第一個後它結束、旗標放掉
        refresher.cancel();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), first).await.unwrap().unwrap(), RefreshRun::Cancelled);
    }

    #[tokio::test]
    async fn flag_is_released_after_a_run_finishes() {
        let server = persona_server(200, json!({ "soul": SOUL, "user": USER })).await;
        let tmp = tempdir().unwrap();
        let refresher = PersonaRefresher::new();
        let remote = remote_for(server.uri());
        for _ in 0..2 {
            let out = refresher.run(&remote, tmp.path(), 3, backoff(), |_| async {}, || true).await;
            assert_eq!(out, RefreshRun::Answered);
        }
    }

    /// 取消之後不再重試、不再打伺服器；取消後新開的刷新也直接結束。
    #[tokio::test]
    async fn cancel_stops_retrying() {
        let server = persona_server(500, json!({ "error": "x" })).await;
        let tmp = tempdir().unwrap();
        let refresher = std::sync::Arc::new(PersonaRefresher::new());
        let remote = std::sync::Arc::new(remote_for(server.uri()));
        let (r, rm, d) = (refresher.clone(), remote.clone(), tmp.path().to_path_buf());
        let task = tokio::spawn(async move {
            r.run(&rm, &d, 8, backoff(), |_| std::future::pending::<()>(), || true).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while persona_hits(&server).await < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        refresher.cancel();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), RefreshRun::Cancelled);
        let hits = persona_hits(&server).await;
        let again = refresher.run(&remote, tmp.path(), 8, backoff(), |_| async {}, || true).await;
        assert_eq!(again, RefreshRun::Cancelled);
        assert_eq!(persona_hits(&server).await, hits, "取消後不再打伺服器");
    }

    /// 離線時不再重試（恢復上線時由呼叫端重新觸發）。
    #[tokio::test]
    async fn offline_stops_retrying() {
        let server = persona_server(500, json!({ "error": "x" })).await;
        let tmp = tempdir().unwrap();
        let slept = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s2 = slept.clone();
        let out = PersonaRefresher::new()
            .run(&remote_for(server.uri()), tmp.path(), 8, backoff(), move |_| {
                s2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {}
            }, || false)
            .await;
        assert_eq!(out, RefreshRun::Offline);
        assert_eq!(persona_hits(&server).await, 1);
        assert_eq!(slept.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// 關掉遠端後一律用本機 vault 的 SOUL，舊快取不能蓋過它。
    #[test]
    fn resolve_ignores_cache_when_remote_disabled() {
        let tmp = tempdir().unwrap();
        let cache = tmp.path().join("cache");
        write_cache(&cache, &persona("遠端的舊人設", "遠端的舊使用者")).unwrap();
        let vault = tmp.path().join("vault");
        let identity = vault.join("mori").join("identity");
        std::fs::create_dir_all(&identity).unwrap();
        std::fs::write(identity.join("SOUL.md"), SOUL).unwrap();
        std::fs::write(identity.join("USER.md"), USER).unwrap();

        let off = resolve_persona(false, Some(&cache), Some(&vault), "mori");
        assert_eq!(off, Some(persona(SOUL, USER)));
        let on = resolve_persona(true, Some(&cache), Some(&vault), "mori");
        assert_eq!(on, Some(persona("遠端的舊人設", "遠端的舊使用者")));
        // 關掉遠端、本機也沒有：沒有人設（不會退回快取）
        assert_eq!(resolve_persona(false, Some(&cache), None, "mori"), None);
        // 啟用但沒有快取：用本機的
        let empty = tmp.path().join("nothing");
        assert_eq!(resolve_persona(true, Some(&empty), Some(&vault), "mori"), Some(persona(SOUL, USER)));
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
        write_cache(tmp.path(), &persona("  \n", USER)).unwrap();
        assert_eq!(load(tmp.path()), None);
        // 壞掉的檔案當沒有
        std::fs::write(tmp.path().join("persona.json"), "not json").unwrap();
        assert_eq!(load(tmp.path()), None);
        // 只有 SOUL 沒有 USER：算有
        write_cache(tmp.path(), &persona(SOUL, "")).unwrap();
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

    /// 沒開 include_persona 的模式：提示詞跟加這個功能之前逐字相同。
    /// 期望字串是寫死的（不拿實作的 format! 來比對）。
    #[test]
    fn compose_without_flag_matches_golden_strings() {
        let p = persona(SOUL, USER);
        let cases: [(&str, &str, &str); 3] = [
            (
                "你是專業翻譯。\n\n- 不解釋",
                "## 情境\n剪貼簿：某段文字",
                "你是專業翻譯。\n\n- 不解釋\n\n---\n\n## 情境\n剪貼簿：某段文字",
            ),
            ("", "", "\n\n---\n\n"),
            ("  前後有空白\n", "\n情境\n", "  前後有空白\n\n\n---\n\n\n情境\n"),
        ];
        for (body, ctx, golden) in cases {
            assert_eq!(compose_agent_prompt(Some(&p), false, body, ctx), golden);
            assert_eq!(compose_agent_prompt(None, false, body, ctx), golden);
        }
    }

    #[test]
    fn compose_with_flag_but_no_persona_matches_current_output() {
        let (body, ctx) = ("模式的工作說明", "## 現在的情境");
        let current = "模式的工作說明\n\n---\n\n## 現在的情境".to_string();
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
