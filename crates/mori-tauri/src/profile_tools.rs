//! Profile 編輯器的輔助動作(#179):複製、更名、優化提示詞、用草稿試跑。
//! 優化與試跑只回傳文字,不寫任何檔案、不貼到別的視窗。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mori_core::llm::{ChatMessage, LlmProvider};
use mori_core::voice_cleanup::{programmatic_cleanup_with, CleanupLevel};
use mori_core::voice_input_profile::{parse_profile, ResolvedProvider};

fn profile_dir(kind: &str) -> Result<PathBuf, String> {
    match kind {
        "voice" => Ok(crate::mori_dir().join("voice_input")),
        "agent" => Ok(crate::mori_dir().join("agent")),
        other => Err(format!("unknown profile kind: {other}")),
    }
}

fn check_stem(stem: &str) -> Result<(), String> {
    if stem.trim().is_empty()
        || stem != stem.trim()
        || stem.starts_with('.')
        || stem.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
    {
        return Err(format!("檔名不能用:{stem:?}"));
    }
    Ok(())
}

fn copy_in(dir: &Path, stem: &str, new_stem: &str) -> Result<(), String> {
    check_stem(stem)?;
    check_stem(new_stem)?;
    let text = std::fs::read(dir.join(format!("{stem}.md"))).map_err(|e| format!("讀取:{e}"))?;
    // create_new:目標已存在就失敗,不覆蓋
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(format!("{new_stem}.md")))
        .map_err(|e| format!("建立 {new_stem}.md:{e}"))?;
    std::io::Write::write_all(&mut file, &text).map_err(|e| format!("寫入:{e}"))
}

fn rename_in(dir: &Path, stem: &str, new_stem: &str) -> Result<(), String> {
    copy_in(dir, stem, new_stem)?;
    std::fs::remove_file(dir.join(format!("{stem}.md"))).map_err(|e| format!("移除舊檔:{e}"))?;
    let active = dir.join("active");
    if std::fs::read_to_string(&active).is_ok_and(|a| a.trim() == stem) {
        std::fs::write(&active, new_stem).map_err(|e| format!("更新 active:{e}"))?;
    }
    Ok(())
}

#[tauri::command]
pub fn profile_copy(kind: String, stem: String, new_stem: String) -> Result<(), String> {
    copy_in(&profile_dir(&kind)?, &stem, &new_stem)
}

#[tauri::command]
pub fn profile_rename(kind: String, stem: String, new_stem: String) -> Result<(), String> {
    // AGENT.md 是找不到 active 時的預設,不能改名
    if kind == "agent" && stem == "AGENT" {
        return Err("預設的 AGENT.md 不能更名,可以用複製".into());
    }
    rename_in(&profile_dir(&kind)?, &stem, &new_stem)
}

async fn ask(named: Option<String>, system: String, user: String) -> Result<String, String> {
    let routing = mori_core::llm::Routing::build_from_config(None).map_err(|e| format!("{e:#}"))?;
    let provider: Arc<dyn LlmProvider> = match named {
        Some(name) => mori_core::llm::build_named_provider(&name, None)
            .map_err(|e| format!("provider {name}:{e:#}"))?,
        None => routing.skill_provider("voice_input_cleanup"),
    };
    let response = provider
        .chat(
            vec![ChatMessage::system(system), ChatMessage::user(user)],
            vec![],
        )
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(response.content.unwrap_or_default().trim().to_string())
}

fn named_provider(provider: ResolvedProvider) -> Option<String> {
    match provider {
        ResolvedProvider::Named(name) => Some(name),
        ResolvedProvider::Default => None,
    }
}

/// 用語音 profile 草稿處理一段文字,步驟比照聽寫(不含視窗 context 與記憶注入)。
#[tauri::command]
pub async fn profile_try(stem: String, text: String, input: String) -> Result<String, String> {
    let profile = parse_profile(&stem, &text);
    let level = profile.cleanup_level_effective();
    let mut out = input.clone();
    if matches!(level, CleanupLevel::Smart) {
        let system = mori_core::agent_profile::preprocess_file_includes(
            &profile.body,
            profile.frontmatter.enable_file_include,
        );
        out = ask(
            named_provider(profile.frontmatter.resolved_provider()),
            system,
            input,
        )
        .await?;
    }
    if !matches!(level, CleanupLevel::None) {
        out = programmatic_cleanup_with(&out, profile.zh_variant_effective());
    }
    let substitute = crate::correction_substitute_config::CorrectionSubstituteConfig::load(
        &crate::mori_dir().join("config.json"),
    );
    if substitute.enabled {
        let md =
            std::fs::read_to_string(crate::mori_dir().join("corrections.md")).unwrap_or_default();
        out = mori_core::corrections_apply::apply_corrections(&out, &md);
    }
    Ok(out)
}

const OPTIMIZE_SYSTEM: &str = "你是提示詞編輯。使用者會給你一份語音助理的 system prompt 草稿。\
把它改寫得更清楚、可執行:保留原本的目的、語言與所有具體要求,不新增使用者沒要求的功能;\
以 #file: 開頭的行原樣保留。只輸出改寫後的提示詞本文,不要說明、不要用程式碼區塊包起來。";

/// 改寫後漏掉的 `#file:` 引用補回結尾,避免校正字典之類的內容默默消失。
fn keep_file_includes(original: &str, rewritten: String) -> String {
    let mut out = rewritten;
    for line in original
        .lines()
        .filter(|l| l.trim_start().starts_with("#file:"))
    {
        if !out.lines().any(|l| l.trim() == line.trim()) {
            out.push_str("\n\n");
            out.push_str(line.trim());
        }
    }
    out
}

/// 回傳改寫後的 body,由前端顯示前後對照,使用者確認才套用到草稿。
#[tauri::command]
pub async fn profile_optimize(stem: String, text: String) -> Result<String, String> {
    let profile = parse_profile(&stem, &text);
    let rewritten = ask(
        named_provider(profile.frontmatter.resolved_provider()),
        OPTIMIZE_SYSTEM.to_string(),
        profile.body.clone(),
    )
    .await?;
    if rewritten.is_empty() {
        return Err("模型沒有回傳內容".into());
    }
    Ok(keep_file_includes(&profile.body, rewritten))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "A").unwrap();
        std::fs::write(dir.path().join("b.md"), "B").unwrap();
        assert!(copy_in(dir.path(), "a", "b").is_err());
        assert!(rename_in(dir.path(), "a", "b").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.md")).unwrap(),
            "B"
        );
        assert!(dir.path().join("a.md").exists());
    }

    #[test]
    fn rename_moves_active_pointer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "A").unwrap();
        std::fs::write(dir.path().join("active"), "a\n").unwrap();
        rename_in(dir.path(), "a", "USER-07.新名字").unwrap();
        assert!(!dir.path().join("a.md").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("active")).unwrap(),
            "USER-07.新名字"
        );
    }

    #[test]
    fn rejects_path_like_names() {
        for bad in ["", " a", "../x", "a/b", "a\\b", ".hidden"] {
            assert!(check_stem(bad).is_err(), "{bad:?}");
        }
        check_stem("USER-01.朋友閒聊 (副本)").unwrap();
    }

    #[test]
    fn optimize_keeps_file_includes() {
        let original = "提示\n\n#file:~/.mori/corrections.md\n";
        assert!(
            keep_file_includes(original, "改寫".into()).ends_with("#file:~/.mori/corrections.md")
        );
        let kept = "改寫\n#file:~/.mori/corrections.md".to_string();
        assert_eq!(keep_file_includes(original, kept.clone()), kept);
    }
}
