//! Linux primary selection + paste-back via xclip shell-out.
//!
//! ## 為什麼是 xclip 不是 arboard / wl-clipboard-rs
//!
//! Mori 強制 `GDK_BACKEND=x11`，跑在 XWayland 環境。XWayland 會把
//! Wayland 剪貼簿透明同步到 X11 selection。
//!
//! - `arboard` 3.6+ 透過 `wl-clipboard-rs` 直接打 Wayland zwlr_data_control
//!   協定 → GNOME portal 看到「不知道是誰在動 clipboard」→ 跳「未知
//!   wl-clipboard 要求剪貼簿存取」對話框。即使 register_host_app 也救不了
//!   （portal 無法把 Wayland-protocol-level 的 client 連回 app ID）。
//! - `xclip` 是純 X11 工具，走 X11 selection API（X server 自己的協定，
//!   走 XWayland）。portal 完全看不到，不會跳對話框。
//!
//! ## 流程
//!
//! - 讀反白：`xclip -selection primary -o`
//! - 寫剪貼簿：`xclip -selection clipboard -i`
//! - 送 paste 鍵:
//!   - **X11 session**(`XDG_SESSION_TYPE=x11`)→ `xdotool key ctrl+v`
//!     不需 daemon / 不需 group 權限,直接走 X server。
//!   - **Wayland session** → `ydotool key ctrl+v`(0.1.x)或
//!     `ydotool key 29:1 47:1 47:0 29:0`(1.x)
//!     需要 `ydotoold` daemon + user 在 `input` group。
//!
//! ## Setup
//!
//! - **Ubuntu 24.04 + X11**:`sudo apt install xclip xdotool` 就夠了,
//!   沒有 daemon 要設、沒有 group 要加。
//! - **Ubuntu 26.04 + Wayland**:`sudo bash setup-wayland-input.sh` from
//!   yazelin/ubuntu-26.04-setup 一次裝 `xclip` + `wl-clipboard` + `ydotool`
//!   + 加 `input` group + 啟 `ydotoold` user service。

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use mori_core::paste::{PasteController, PasteResult};
use tauri::AppHandle;

/// 最大允許的反白字數 — 太長就視為使用者選了整篇，不適合直接送 Whisper /
/// LLM tool args。1500 是經驗值(中文 ~2000 token,加上提示 + 結果輸出
/// 大概 5-6K total,留有餘地給 Groq gpt-oss-120b TPM)。
const MAX_SELECTION_CHARS: usize = 1500;

/// 讀 X11 PRIMARY selection（滑鼠反白文字）— shell-out 給 xclip。
///
/// xclip 是純 X11 工具，透過 XWayland 看到 Wayland 剪貼簿的同步版本，
/// 不碰 Wayland portal，不會跳對話框。失敗 / 反白為空 → 回 None。
pub fn read_primary_selection() -> Option<String> {
    let output = Command::new("xclip")
        .args(["-selection", "primary", "-o"])
        .output()
        .ok()?;
    if !output.status.success() {
        // 反白為空時 xclip 會 exit 1，正常忽略
        tracing::trace!(status = ?output.status, "xclip primary selection empty / unavailable");
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let truncated = if trimmed.chars().count() > MAX_SELECTION_CHARS {
        let head: String = trimmed.chars().take(MAX_SELECTION_CHARS).collect();
        tracing::info!(
            total = trimmed.chars().count(),
            kept = MAX_SELECTION_CHARS,
            "primary selection truncated for context",
        );
        head
    } else {
        trimmed.to_string()
    };

    Some(truncated)
}

/// PasteController 的 Linux 實作:**Tauri 剪貼簿插件**寫剪貼簿(用
/// Mori 自己 process 走 portal,不會跳「未知 wl-clipboard 要求權限」對話
/// 框)+ ydotool 模擬 Ctrl+V。
///
/// 之前用 `wl-copy` shell-out 會在 GNOME 50 的 xdg-desktop-portal
/// 跳「未知 wl-clipboard」權限對話框,使用者每次都要手動點允許 — 改
/// 走 Tauri plugin 之後 Mori 是已註冊的 host app(via portal_hotkey
/// 的 register_host_app),GNOME 就視為 trusted。
pub struct LinuxPasteController {
    // 5F: 改用 xclip shell-out 後不再需要 AppHandle（不走 Tauri clipboard plugin）。
    // 保留空 struct 維持 trait object 介面。
    _private: (),
}

impl LinuxPasteController {
    pub fn new(_app: AppHandle) -> Self {
        Self { _private: () }
    }
}

/// 貼上後等多久再還原剪貼簿。目標程式收到貼上鍵後才讀剪貼簿,太早還原會貼到
/// 舊內容。跟 Windows 版同值。
const CLIPBOARD_RESTORE_DELAY_MS: u64 = 700;

/// 貼上前備份的剪貼簿內容(#185)。
struct ClipboardBackup {
    target: &'static str,
    data: Vec<u8>,
}

/// xclip 一次只能提供一種格式,從原本的 TARGETS 挑最能代表內容的那個:
/// 檔案 > 純文字 > 圖片 > HTML。
fn pick_backup_target(targets: &str) -> Option<&'static str> {
    [
        "x-special/gnome-copied-files",
        "text/uri-list",
        "UTF8_STRING",
        "image/png",
        "image/jpeg",
        "image/bmp",
        "text/html",
    ]
    .into_iter()
    .find(|want| targets.lines().any(|t| t == *want))
}

/// 讀 CLIPBOARD 的指定格式。用 `timeout` 包住:持有剪貼簿的程式沒回應時
/// xclip 會一直等,不能因此擋住貼上。
fn read_clipboard(target: &str) -> Option<Vec<u8>> {
    let output = Command::new("timeout")
        .args(["1", "xclip", "-selection", "clipboard", "-o", "-t", target])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

fn write_clipboard(target: &str, data: &[u8]) -> Result<()> {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", target, "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn xclip — is xclip installed? run setup-wayland-input.sh")?;
    child
        .stdin
        .take()
        .context("get xclip stdin")?
        .write_all(data)
        .context("write to xclip stdin")?;
    // xclip 讀完 stdin 就 fork 到背景持有 selection,前景行程隨即結束。
    let status = child.wait().context("wait for xclip")?;
    if !status.success() {
        anyhow::bail!("xclip exited {status}");
    }
    Ok(())
}

fn backup_clipboard() -> Option<ClipboardBackup> {
    let targets = read_clipboard("TARGETS")?;
    let target = pick_backup_target(&String::from_utf8_lossy(&targets))?;
    let data = read_clipboard(target).filter(|d| !d.is_empty())?;
    Some(ClipboardBackup { target, data })
}

/// 剪貼簿仍是我們寫入的文字才還原,不蓋掉使用者新複製的內容。
fn restore_clipboard_if_unchanged(backup: &ClipboardBackup, written: &str) -> &'static str {
    if read_clipboard("UTF8_STRING").as_deref() != Some(written.as_bytes()) {
        return "clipboard_changed";
    }
    match write_clipboard(backup.target, &backup.data) {
        Ok(()) => "restored",
        Err(_) => "restore_failed",
    }
}

fn schedule_clipboard_restore(backup: ClipboardBackup, written: String) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS)).await;
        let reason = restore_clipboard_if_unchanged(&backup, &written);
        let ok = reason == "restored";
        tracing::info!(
            ok,
            reason,
            target = backup.target,
            "clipboard restore after paste"
        );
        mori_core::event_log::append(serde_json::json!({
            "kind": "clipboard_restore",
            "ok": ok,
            "reason": reason,
            "target": backup.target,
        }));
    });
}

/// AT-SPI `ATSPI_STATE_ACTIVE`:state 陣列第一個 word 的 bit 1。
fn is_active_state(states: &[u32]) -> bool {
    states.first().is_some_and(|word| word & (1 << 1) != 0)
}

const ATSPI_ROOT: &str = "/org/a11y/atspi/accessible/root";
const ATSPI_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
/// 沒回應的程式不能拖住貼上。
const ATSPI_APP_TIMEOUT: Duration = Duration::from_millis(200);
const ATSPI_TOTAL_TIMEOUT: Duration = Duration::from_millis(500);

type AtspiRef = (String, zbus::zvariant::OwnedObjectPath);

async fn atspi_children(
    bus: &zbus::Connection,
    name: &str,
    path: &str,
) -> zbus::Result<Vec<AtspiRef>> {
    bus.call_method(Some(name), path, Some(ATSPI_ACCESSIBLE), "GetChildren", &())
        .await?
        .body()
        .deserialize()
}

/// 這個程式有作用中的視窗就回它的程式名稱。
async fn atspi_active_app(bus: &zbus::Connection, app: AtspiRef) -> Option<String> {
    let (name, path) = app;
    for (win_name, win_path) in atspi_children(bus, &name, path.as_str()).await.ok()? {
        let states: Vec<u32> = bus
            .call_method(
                Some(win_name.as_str()),
                win_path.as_str(),
                Some(ATSPI_ACCESSIBLE),
                "GetState",
                &(),
            )
            .await
            .ok()?
            .body()
            .deserialize()
            .ok()?;
        if is_active_state(&states) {
            let pid: u32 = bus
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetConnectionUnixProcessID",
                    &(name.as_str(),),
                )
                .await
                .ok()?
                .body()
                .deserialize()
                .ok()?;
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
            return Some(comm.trim().to_string());
        }
    }
    None
}

async fn atspi_focused_process_inner() -> zbus::Result<Option<String>> {
    let session = zbus::Connection::session().await?;
    let address: String = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    let bus = zbus::connection::Builder::address(address.as_str())?
        .build()
        .await?;
    let apps = atspi_children(&bus, "org.a11y.atspi.Registry", ATSPI_ROOT).await?;
    let queries = apps.into_iter().map(|app| {
        let bus = &bus;
        async move {
            tokio::time::timeout(ATSPI_APP_TIMEOUT, atspi_active_app(bus, app))
                .await
                .ok()
                .flatten()
        }
    });
    let mut active: Vec<String> = futures_util::future::join_all(queries)
        .await
        .into_iter()
        .flatten()
        .collect();
    // 超過一個說自己是作用中就當作不知道,避免猜錯。
    Ok((active.len() == 1).then(|| active.remove(0)))
}

/// Wayland 原生視窗 xdotool 看不到,改問 GNOME 的無障礙匯流排(AT-SPI),
/// 不需裝擴充套件。沒有支援無障礙介面的程式會回 None。
async fn atspi_focused_process() -> Option<String> {
    match tokio::time::timeout(ATSPI_TOTAL_TIMEOUT, atspi_focused_process_inner()).await {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            tracing::debug!(?e, "AT-SPI focus query failed");
            None
        }
        Err(_) => {
            tracing::debug!("AT-SPI focus query timed out");
            None
        }
    }
}

/// Terminal app 用 Ctrl+Shift+V（Ctrl+V 在 terminal 是「送 literal ^V 字元」）。
/// 其他 app 都用 Ctrl+V。比對 process_name（lowercase）的子字串。
fn needs_shift_for_paste(process_name: &str) -> bool {
    let p = process_name.to_lowercase();
    [
        "gnome-terminal", "kgx", "ptyxis",     // GNOME 系列
        "kitty", "alacritty", "wezterm",       // 流行 terminal
        "foot", "tilix", "terminator", "xterm", "ghostty",
        "konsole", "urxvt", "rxvt",
    ]
    .iter()
    .any(|t| p.contains(t))
}

impl LinuxPasteController {
    /// 主要的 paste-back：
    /// 1. profile 設了 `paste_shortcut` → 完全照辦
    /// 2. 沒設 → 用 process name 偵測 terminal vs 一般 app。Wayland 上先問
    ///    AT-SPI,因為呼叫端給的名稱(xdotool)看不到原生 Wayland 視窗
    /// 3. 偵測失敗 → fallback Ctrl+V
    pub async fn paste_back_for_process(
        &self,
        text: &str,
        process_name: &str,
        override_shortcut: Option<mori_core::voice_input_profile::PasteShortcut>,
    ) -> Result<PasteResult> {
        // 要在寫剪貼簿、送按鍵之前問,拿到的才是使用者正在打字的那個視窗。
        let focused = if override_shortcut.is_none() && !crate::x11_hotkey::is_x11_session() {
            atspi_focused_process().await
        } else {
            None
        };
        let process_name = focused.as_deref().unwrap_or(process_name);

        // 貼上前先備份使用者原本複製的內容,貼完再還原(#185)。
        let backup = backup_clipboard();

        // 用 xclip 寫 X11 CLIPBOARD（純 X11，不碰 Wayland portal，不會跳對話框）。
        // XWayland 會把 X11 CLIPBOARD 同步到 Wayland clipboard，所有 app 都拿得到。
        write_clipboard("UTF8_STRING", text.as_bytes())?;

        tokio::time::sleep(Duration::from_millis(80)).await;

        use mori_core::voice_input_profile::PasteShortcut;
        let use_shift_v = match override_shortcut {
            Some(PasteShortcut::CtrlShiftV) => true,
            Some(PasteShortcut::CtrlV) => false,
            None => needs_shift_for_paste(process_name),
        };
        let label = if use_shift_v { "Ctrl+Shift+V" } else { "Ctrl+V" };

        // X11 session 用 xdotool — 不需 ydotoold daemon、不需 user 在 input
        // group,直接走 X server,Ubuntu 24.04 + X11 開箱可用。
        // Wayland session 仍用 ydotool(XGrabKey 在 Wayland 被擋,paste key
        // 注入也是,只能走 uinput-level 的 ydotool)。
        let on_x11 = crate::x11_hotkey::is_x11_session();
        let outcome = if on_x11 {
            run_xdotool_paste(use_shift_v)
        } else {
            run_ydotool_paste(use_shift_v)
        };

        match outcome {
            Ok(()) => {
                tracing::info!(
                    chars = text.chars().count(),
                    target_process = %process_name,
                    paste_keys = label,
                    tool = if on_x11 { "xdotool" } else { "ydotool" },
                    "paste-back dispatched",
                );
                // 只有貼上鍵送出了才還原;失敗時文字要留在剪貼簿給使用者自己貼。
                if let Some(backup) = backup {
                    schedule_clipboard_restore(backup, text.to_string());
                }
                Ok(PasteResult::Pasted)
            }
            Err(e) => {
                tracing::warn!(
                    ?e,
                    tool = if on_x11 { "xdotool" } else { "ydotool" },
                    "paste-back tool failed — text in clipboard only.",
                );
                Ok(PasteResult::ClipboardOnly)
            }
        }
    }
}

/// X11:`xdotool key ctrl+v` / `ctrl+shift+v`。
/// xdotool 走 X server XTEST extension,無需 daemon 或 group 權限。
fn run_xdotool_paste(use_shift_v: bool) -> Result<()> {
    let key_spec = if use_shift_v { "ctrl+shift+v" } else { "ctrl+v" };
    let status = Command::new("xdotool")
        .args(["key", key_spec])
        .status()
        .context("spawn xdotool — is xdotool installed? sudo apt install xdotool")?;
    if !status.success() {
        anyhow::bail!("xdotool exited {status}");
    }
    Ok(())
}

/// Wayland:依 ydotool 版本送名稱或 Linux keycode 序列。
/// Linux keycodes:29=Ctrl, 42=Shift, 47=V。
/// 需 ydotoold daemon + user 在 input group。
fn run_ydotool_paste(use_shift_v: bool) -> Result<()> {
    let keys = ydotool_paste_args(use_shift_v, ydotool_wants_named_keys());
    let status = Command::new("ydotool")
        .arg("key")
        .args(keys)
        .status()
        .context("spawn ydotool — is ydotoold running + user in input group?")?;
    if !status.success() {
        anyhow::bail!("ydotool exited {status}");
    }
    Ok(())
}

/// 0.1.x(Ubuntu 24.04)吃 `ctrl+v`;1.x 吃 `<keycode>:<state>`。
/// 餵錯時 0.1.x 仍 exit 0,但會打出 `2442` 之類的垃圾字元,所以不能靠
/// exit status 判斷。`key --help` 裡的這句是兩代之間穩定的區別。
fn ydotool_help_uses_named_keys(help: &str) -> bool {
    help.contains("separated by plus")
}

fn ydotool_wants_named_keys() -> bool {
    static NAMED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NAMED.get_or_init(|| {
        Command::new("ydotool")
            .args(["key", "--help"])
            .output()
            .map(|output| {
                let help = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
                ydotool_help_uses_named_keys(&help)
            })
            .unwrap_or(false)
    })
}

fn ydotool_paste_args(use_shift_v: bool, named_keys: bool) -> Vec<&'static str> {
    if named_keys {
        if use_shift_v {
            vec!["ctrl+shift+v"]
        } else {
            vec!["ctrl+v"]
        }
    } else if use_shift_v {
        vec!["29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
    } else {
        vec!["29:1", "47:1", "47:0", "29:0"]
    }
}

#[async_trait]
impl PasteController for LinuxPasteController {
    /// trait 預設方法：不知道 process / 沒 profile override 時 fallback 用 Ctrl+V
    async fn paste_back(&self, text: &str) -> Result<PasteResult> {
        self.paste_back_for_process(text, "", None).await
    }
}

/// 平台抽象別名 — main.rs 透過這個用,不直接綁 Linux/Windows。
pub type PlatformPasteController = LinuxPasteController;

/// auto-enter:ydotool keycode 28 (KEY_ENTER) press+release。
/// 失敗只 warn 不 bail — 失敗 user 自己按 Enter 即可。
pub fn send_enter() {
    let keys: &[&str] = if ydotool_wants_named_keys() {
        &["enter"]
    } else {
        &["28:1", "28:0"]
    };
    let result = Command::new("ydotool").arg("key").args(keys).status();
    match result {
        Ok(s) if s.success() => tracing::debug!("auto-enter sent via ydotool"),
        Ok(s) => tracing::warn!(status = ?s, "ydotool auto-enter exited non-zero"),
        Err(e) => tracing::warn!(?e, "ydotool auto-enter spawn failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_backup_target_by_content_kind() {
        let files = "TARGETS\nUTF8_STRING\ntext/uri-list\nx-special/gnome-copied-files";
        assert_eq!(
            pick_backup_target(files),
            Some("x-special/gnome-copied-files")
        );
        assert_eq!(
            pick_backup_target("text/html\nUTF8_STRING"),
            Some("UTF8_STRING")
        );
        assert_eq!(
            pick_backup_target("text/html\nimage/png"),
            Some("image/png")
        );
        assert_eq!(pick_backup_target("TARGETS\nTIMESTAMP"), None);
    }

    /// 會改寫剪貼簿,只在拋棄式的 X server 上手動跑:
    /// `xvfb-run cargo test -p mori-tauri --bin mori-tauri clipboard_round_trip -- --ignored`
    #[test]
    #[ignore = "needs a throwaway X server"]
    fn clipboard_round_trip() {
        let png = [0x89u8, b'P', b'N', b'G', 0, 1, 2, 255];
        for (target, data) in [
            ("UTF8_STRING", "原本的文字 A\n第二行".as_bytes()),
            ("image/png", &png[..]),
            ("text/uri-list", b"file:///tmp/a.txt\r\n".as_slice()),
        ] {
            write_clipboard(target, data).unwrap();
            let backup = backup_clipboard().expect("backup");
            write_clipboard("UTF8_STRING", "聽寫結果".as_bytes()).unwrap();
            assert_eq!(
                restore_clipboard_if_unchanged(&backup, "聽寫結果"),
                "restored"
            );
            assert_eq!(read_clipboard(target).as_deref(), Some(data), "{target}");
        }

        // 貼上期間使用者複製了 B:保留 B
        write_clipboard("UTF8_STRING", b"A").unwrap();
        let backup = backup_clipboard().expect("backup");
        write_clipboard("UTF8_STRING", "聽寫結果".as_bytes()).unwrap();
        write_clipboard("UTF8_STRING", b"B").unwrap();
        assert_eq!(
            restore_clipboard_if_unchanged(&backup, "聽寫結果"),
            "clipboard_changed"
        );
        assert_eq!(read_clipboard("UTF8_STRING").as_deref(), Some(&b"B"[..]));
    }

    #[test]
    fn reads_atspi_active_bit() {
        assert!(is_active_state(&[1 << 1, 0]));
        assert!(!is_active_state(&[1 << 2, 1 << 1]));
        assert!(!is_active_state(&[]));
    }

    /// 查目前桌面的前景程式(唯讀),手動跑:
    /// `cargo test -p mori-tauri --bin mori-tauri print_focused_process -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a live desktop session"]
    async fn print_focused_process() {
        println!("focused={:?}", atspi_focused_process().await);
    }

    #[test]
    fn detects_ydotool_0_1_named_key_help() {
        assert!(ydotool_help_uses_named_keys(
            "Each key sequence can be modifiers and keys, separated by plus (+)",
        ));
        assert!(!ydotool_help_uses_named_keys(
            "Usage: ydotool key [--key-delay] <keycode:state>...",
        ));
    }

    #[test]
    fn builds_named_paste_args_for_ydotool_0_1() {
        assert_eq!(ydotool_paste_args(false, true), vec!["ctrl+v"]);
        assert_eq!(ydotool_paste_args(true, true), vec!["ctrl+shift+v"]);
    }

    #[test]
    fn builds_keycode_paste_args_for_ydotool_1() {
        assert_eq!(
            ydotool_paste_args(false, false),
            vec!["29:1", "47:1", "47:0", "29:0"],
        );
        assert_eq!(
            ydotool_paste_args(true, false),
            vec!["29:1", "42:1", "47:1", "47:0", "42:0", "29:0"],
        );
    }
}

/// 啟動時的健康檢查 — 看必要工具在不在 PATH,缺什麼早警告。**不要**
/// fail app — 反白即改寫只是 phase 4C 的功能,沒它 Mori 還是能跑(語音、
/// 剪貼簿、記憶都不受影響)。只是讓 user 早點知道為何 paste-back 待會
/// 會 fallback 到 ClipboardOnly。
///
/// 依 session type 檢不同工具:
/// - X11(`XDG_SESSION_TYPE=x11`)→ `xclip` + `xdotool`(走 X server,
///   無需 daemon,Ubuntu 24.04 + X11 開箱可用)
/// - Wayland → `xclip` + `ydotool`(需 daemon + input group,setup-wayland-
///   input.sh 一次裝齊)
pub fn warn_if_setup_missing() {
    let on_x11 = crate::x11_hotkey::is_x11_session();
    let required: &[&str] = if on_x11 {
        &["xclip", "xdotool"]
    } else {
        &["xclip", "ydotool"]
    };
    for tool in required {
        let ok = Command::new("which")
            .arg(tool)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let hint = if on_x11 {
                "sudo apt install xclip xdotool"
            } else {
                "跑 yazelin/ubuntu-26.04-setup 的 setup-wayland-input.sh 裝齊"
            };
            tracing::warn!(
                tool,
                hint,
                "selection / paste-back tool missing — phase 4C 功能會降級。",
            );
        }
    }
}
