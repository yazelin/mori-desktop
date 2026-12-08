// 5L-2: ~/.mori/config.json typed form + raw JSON 雙模式編輯器。
//
// 設計:
// - 預設 Form view:常用欄位 typed inputs / dropdowns
// - Raw JSON view:textarea + 即時 parse 驗證,給 power user 加 routing.skills
//   等進階欄位
// - 兩個 view 共用一個 JSON state source-of-truth;切換時自動 sync,
//   未列在 form 的 key 也會保留(round-trip 不丟資料)
// - 儲存:寫整個 JSON 物件

import React, { useEffect, useMemo, useState, type SVGProps } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { useTranslation } from "react-i18next";
import { setLocale } from "../i18n";
import { listThemes, setActiveTheme, themesDir, loadActiveTheme, type ThemeEntry } from "../theme";
import { Select } from "../Select";
import { HotkeyInput } from "../HotkeyInput";
import { correctionProblems } from "../correctionsCheck";
import { normalizeChord, pasteLastProblem } from "../hotkeyChord";
import {
  IconHome,
  IconCloud,
  IconVoiceMic,
  IconTree,
  IconKeyboard,
  IconClipboard,
  IconPencil,
  IconAnnuli,
  IconLightning,
} from "../icons";

// 5P-6: character pack picker
type CharacterEntry = {
  stem: string;
  display_name: string;
  author: string;
  version: string;
};

const MORI_SPRITE_STUDIO_URL = "https://mori-sprite-studio.vercel.app/";

interface MoriArtifact {
  artifact_id: string;
  kind: string;
  path: string;
  visibility: string;
  mime: string;
  suggested_actions: string[];
}

type SaveStatus =
  | { kind: "idle" }
  | { kind: "saving" }
  | { kind: "ok" }
  | { kind: "err"; message: string };

// 已知的 named providers schema(typed fields)— 來源是 mori-core/src/llm/mod.rs。
// 任何在 config.json `providers.<name>` 但**不在**這 registry 的, render 時 fallback
// 到通用 KvTable editor(讓 user 自訂 OpenAI-compat 端點之類也能直接編輯)。
//
// 順序就是 UI 上 card 的展示順序。
const PROVIDER_SCHEMAS: Record<string, { fields: ProviderField[]; topHintKey?: string }> = {
  groq: {
    fields: [
      { key: "api_key", label: "api_key", secret: true, hint: "gsk_... — 這裡填或設 $GROQ_API_KEY env(env 優先)" },
      { key: "model", label: "model", hint: "openai/gpt-oss-120b" },
      { key: "stt_model", label: "stt_model", hint: "whisper-large-v3-turbo" },
    ],
  },
  gemini: {
    fields: [
      { key: "model", label: "model", hint: "gemini-3.1-flash-lite-preview" },
      { key: "api_base", label: "api_base", hint: "https://generativelanguage.googleapis.com/v1beta/openai/" },
    ],
    topHintKey: "config_tab.rows.hint_llm_gemini_key",
  },
  ollama: {
    fields: [
      { key: "base_url", label: "base_url", hint: "http://localhost:11434" },
      { key: "model", label: "model", hint: "qwen3:8b" },
    ],
  },
  "claude-bash": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `claude`(已裝過就在 PATH 上)。完整路徑也可。" },
      { key: "model", label: "model", hint: "(留空用 claude CLI 內建預設)" },
      { key: "mori_cli_path", label: "mori_cli_path", hint: "(留空 Mori 自動偵測)" },
    ],
    topHintKey: "config_tab.rows.hint_llm_bash_proxy",
  },
  "claude-cli": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `claude`" },
      { key: "model", label: "model" },
    ],
    topHintKey: "config_tab.rows.hint_llm_chat_proxy",
  },
  "agy-bash": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `agy`(Antigravity CLI,取代已停止服務的 gemini CLI)" },
      { key: "model", label: "model", hint: "(留空用 agy 內建預設)" },
      { key: "mori_cli_path", label: "mori_cli_path", hint: "(留空 Mori 自動偵測)" },
    ],
    topHintKey: "config_tab.rows.hint_llm_bash_proxy",
  },
  "agy-cli": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `agy`(同 agy-bash)" },
      { key: "model", label: "model" },
    ],
    topHintKey: "config_tab.rows.hint_llm_chat_proxy",
  },
  "gemini-bash": {
    fields: [
      { key: "binary", label: "binary", hint: "(已停用:個人帳號自 2026-06-18 起 gemini CLI 停止服務,請改用 agy-bash)通常填 `gemini`" },
      { key: "model", label: "model", hint: "(留空用 gemini CLI 內建預設)" },
      { key: "mori_cli_path", label: "mori_cli_path", hint: "(留空 Mori 自動偵測)" },
    ],
    topHintKey: "config_tab.rows.hint_llm_bash_proxy",
  },
  "gemini-cli": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `gemini`(同 gemini-bash)" },
      { key: "model", label: "model" },
    ],
    topHintKey: "config_tab.rows.hint_llm_chat_proxy",
  },
  "codex-bash": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `codex`(Windows 需 v0.130+ JS 版,native 變體不支援 Win)" },
      { key: "model", label: "model", hint: "(留空用 codex CLI 內建預設)" },
      { key: "mori_cli_path", label: "mori_cli_path", hint: "(留空 Mori 自動偵測)" },
    ],
    topHintKey: "config_tab.rows.hint_llm_bash_proxy",
  },
  "codex-cli": {
    fields: [
      { key: "binary", label: "binary", hint: "通常填 `codex`(同 codex-bash)" },
      { key: "model", label: "model" },
    ],
    topHintKey: "config_tab.rows.hint_llm_chat_proxy",
  },
  "whisper-local": {
    fields: [
      { key: "model_path", label: "model_path", hint: "~/.mori/models/ggml-small.bin(去 Deps 頁一鍵下載)" },
      { key: "server_binary", label: "server_binary", hint: "~/.mori/bin/whisper-server[.exe](去 Deps 頁一鍵下載,或填絕對路徑指向 GPU 版本)" },
      { key: "language", label: "language", hint: "zh / en / auto(留空 = auto detect)" },
    ],
    topHintKey: "config_tab.rows.hint_llm_whisper_server",
  },
};

// 已知 provider 的 name 列表(給上方 dropdown 用)。
const KNOWN_PROVIDERS = Object.keys(PROVIDER_SCHEMAS);

const STT_PROVIDERS = ["groq", "whisper-local"] as const;

// type ProviderField defined further down, but PROVIDER_SCHEMAS above
// references it — TypeScript hoists type declarations so this works.

function Section({
  title,
  hint,
  children,
}: {
  title: string;
  hint?: string;
  children: React.ReactNode;
}) {
  return (
    <section className="mori-config-section">
      <h3 className="mori-config-section-title">{title}</h3>
      {hint && <p className="mori-config-section-hint">{hint}</p>}
      {children}
    </section>
  );
}

function StatusBadge({ status }: { status: SaveStatus }) {
  const { t } = useTranslation();
  if (status.kind === "idle") return null;
  if (status.kind === "saving") return <span className="mori-save-status saving">{t("common.loading")}</span>;
  if (status.kind === "ok") return <span className="mori-save-status ok">{t("common.ok_saved")}</span>;
  return <span className="mori-save-status err">✗ {status.message}</span>;
}

function FormRow({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="mori-form-row">
      <div className="mori-form-row-label">
        <span>{label}</span>
        {hint && <HintTooltip>{hint}</HintTooltip>}
      </div>
      <div className="mori-form-row-input">{children}</div>
    </div>
  );
}

/** ⓘ icon + hover/focus 後出 popover 顯示 hint。把長 hint 從 inline 文字
 *  改成 on-demand 提示,大幅減少 Config tab 垂直密度。
 *
 *  v0.4.2:popover 用 React Portal 渲染到 document.body — 之前 CSS-only
 *  absolute popover 會被 ancestor 的 overflow:hidden / scroll container 切掉
 *  (Config sticky subnav layout + tab scrollable 共同造成)。Portal 直接
 *  脫離 DOM 子樹,position:fixed + getBoundingClientRect 動態算位置就解。 */
function HintTooltip({ children }: { children: React.ReactNode }) {
  const { t } = useTranslation();
  const anchorRef = React.useRef<HTMLSpanElement>(null);
  const [open, setOpen] = React.useState(false);
  const [pos, setPos] = React.useState<{ top: number; left: number }>({ top: 0, left: 0 });

  const place = () => {
    const el = anchorRef.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    // popover 預設展開在 icon 下方 4px;若 viewport 右側不夠 280px,改靠右對齊
    const viewportW = window.innerWidth;
    const popoverW = 280;
    const left = Math.min(r.left, viewportW - popoverW - 8);
    setPos({ top: r.bottom + 4, left: Math.max(8, left) });
  };

  const show = () => {
    place();
    setOpen(true);
  };
  const hide = () => setOpen(false);

  return (
    <>
      <span
        ref={anchorRef}
        className="mori-hint"
        tabIndex={0}
        aria-label={t("config_tab.rows.help_aria")}
        onMouseEnter={show}
        onMouseLeave={hide}
        onFocus={show}
        onBlur={hide}
      >
        <span className="mori-hint-icon">ⓘ</span>
      </span>
      {open &&
        createPortal(
          <div
            className="mori-hint-popover portal"
            style={{ top: pos.top, left: pos.left }}
            // 滑進 popover 不會消失(讓 user 能複製文字)
            onMouseEnter={() => setOpen(true)}
            onMouseLeave={hide}
          >
            {children}
          </div>,
          document.body,
        )}
    </>
  );
}

type SubTabId =
  | "quick"
  | "llm"
  | "voice"
  | "appearance"
  | "hotkey"
  | "x11"
  | "annuli"
  | "corrections"
  | "notifications"
  | "raw";

interface SubTabSpec {
  id: SubTabId;
  label: string;
  Icon: React.ComponentType<SVGProps<SVGSVGElement>>;
}

/** Config tab 左側垂直 sub-nav。x11 sub-tab 由 caller 決定是否傳入。 */
function SubTabNav({
  active,
  onChange,
  tabs,
  dirtyJson,
}: {
  active: SubTabId;
  onChange: (id: SubTabId) => void;
  tabs: SubTabSpec[];
  dirtyJson: boolean;
}) {
  const { t } = useTranslation();
  return (
    <nav className="mori-config-subnav">
      {tabs.map((tab) => {
        const Icon = tab.Icon;
        return (
          <button
            key={tab.id}
            type="button"
            className={`mori-config-subtab ${active === tab.id ? "active" : ""}`}
            onClick={() => onChange(tab.id)}
          >
            <span className="mori-config-subtab-icon">
              <Icon width={14} height={14} />
            </span>
            <span className="mori-config-subtab-label">{tab.label}</span>
            {dirtyJson && tab.id === "raw" && (
              <span className="mori-config-subtab-dirty" title={t("config_tab.rows.json_dirty_title")} />
            )}
          </button>
        );
      })}
    </nav>
  );
}

function KvTable({
  rows,
  setRows,
  keyPlaceholder,
  valuePlaceholder,
  valueIsSecret = false,
}: {
  rows: Array<{ k: string; v: string }>;
  setRows: (rows: Array<{ k: string; v: string }>) => void;
  keyPlaceholder?: string;
  valuePlaceholder?: string;
  valueIsSecret?: boolean;
}) {
  const { t } = useTranslation();
  // 之前用 props.rows 直接驅動 render — 但 parent 的 setRows callback 會把
  // 空 key 的 row 過濾掉(不能寫進 JSON object),導致按「+ 新增」加的空白
  // row 在下一個 render 就被父層 filter 掉、看起來像按鈕沒反應。
  //
  // 改用 internal state:KvTable 保有「正在編輯的」rows(含空白草稿),
  // 父層只收到非空 key 的 rows 寫進 cfg。第一次掛載從 props 初始化;之後
  // 只在 localRows 仍空時 sync from prop(處理 config 異步載入慢於 mount
  // 的 race) — user 開始編輯後不沖掉草稿。
  const [localRows, setLocalRows] = useState<Array<{ k: string; v: string }>>(rows);
  // Fix v0.3.2 follow-up: ConfigTab 第一次點進「快速設定」時 raw 還在 config_read
  // async 載入, apiKeysRows 是空陣列 → KvTable mount 把 [] 鎖進 localRows;
  // 之後 config 載完 rows 變非空 KvTable 不會 sync,user 看到空白以為沒設定。
  // 切走 sub-tab 再切回來 KvTable remount 才拿到。修:rows 從空變非空時 sync。
  useEffect(() => {
    if (localRows.length === 0 && rows.length > 0) {
      setLocalRows(rows);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rows]);
  const update = (i: number, field: "k" | "v", value: string) => {
    const next = [...localRows];
    next[i] = { ...next[i], [field]: value };
    apply(next);
  };
  const remove = (i: number) => apply(localRows.filter((_, j) => j !== i));
  const add = () => apply([...localRows, { k: "", v: "" }]);
  // 寫回父層只給有 key 的 row;空白 key 是「正在 typing」的草稿,留在本地。
  const apply = (next: Array<{ k: string; v: string }>) => {
    setLocalRows(next);
    setRows(next.filter((r) => r.k.trim()));
  };
  return (
    <div className="mori-kv-table">
      {localRows.map((r, i) => (
        <div key={i} className="mori-kv-row">
          <input
            className="mori-kv-key"
            value={r.k}
            onChange={(e) => update(i, "k", e.target.value)}
            placeholder={keyPlaceholder}
          />
          <input
            className="mori-kv-value"
            type={valueIsSecret ? "password" : "text"}
            value={r.v}
            onChange={(e) => update(i, "v", e.target.value)}
            placeholder={valuePlaceholder}
            autoComplete="off"
          />
          <button className="mori-btn small ghost" onClick={() => remove(i)} title={t("config_tab.rows.remove_button_title")}>✕</button>
        </div>
      ))}
      <button className="mori-btn small" onClick={add}>{t("config_tab.rows.add_button")}</button>
    </div>
  );
}

// ─── helpers:JSON ↔ form state ──────────────────────────────────────

type AnyObj = Record<string, any>;

function getStr(obj: AnyObj | undefined, key: string, fallback = ""): string {
  const v = obj?.[key];
  return typeof v === "string" ? v : v == null ? fallback : String(v);
}

function setStrOrUndef(obj: AnyObj, key: string, value: string) {
  if (value === "") delete obj[key];
  else obj[key] = value;
}

function ensureSubObj(obj: AnyObj, key: string): AnyObj {
  if (!obj[key] || typeof obj[key] !== "object") obj[key] = {};
  return obj[key];
}

// brand-3: theme picker — 列 ~/.mori/themes/*.json 給 user 選 / reload。
// 內建 dark / light + 任何 user 自訂 json file 都會列出。
function ThemeSection() {
  const { t } = useTranslation();
  const [themes, setThemes] = useState<ThemeEntry[]>([]);
  const [active, setActive] = useState<string>("dark");
  const [dir, setDir] = useState<string>("");
  const [busy, setBusy] = useState(false);

  const refresh = async () => {
    try {
      const list = await listThemes();
      setThemes(list);
    } catch (e) {
      console.error("[theme] list failed", e);
    }
    try {
      const res = await loadActiveTheme();
      if (res) setActive(res[0]);
    } catch (e) {
      console.error("[theme] active failed", e);
    }
  };

  useEffect(() => {
    refresh();
    themesDir().then(setDir).catch(console.error);
  }, []);

  const handleChange = async (stem: string) => {
    setBusy(true);
    try {
      await setActiveTheme(stem);
      setActive(stem);
    } catch (e) {
      console.error("[theme] set active failed", e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section
      title={t("config_tab.sections.appearance_theme")}
      hint={t("config_tab.sections.appearance_theme_hint")}
    >
      <FormRow label="theme" hint={t("config_tab.rows.theme_active")}>
        <Select
          value={active}
          onChange={handleChange}
          disabled={busy}
          options={themes.map((theme) => ({
            value: theme.stem,
            label: `${theme.name}${theme.builtin ? "" : "  (custom)"}  · ${theme.base}`,
          }))}
        />
      </FormRow>
      <FormRow label="themes folder" hint={t("config_tab.rows.themes_folder")}>
        <div className="mori-theme-path-row">
          <code className="mori-theme-path">{dir || "(loading…)"}</code>
          <button
            className="mori-btn small"
            onClick={refresh}
            disabled={busy}
            title={t("config_tab.rows.themes_folder_rescan")}
          >Reload</button>
        </div>
      </FormRow>
    </Section>
  );
}

// 5E-3: VoiceInput inject_memory_types chips。同 ProfileEditor 的
// MemoryTypeChipsEditor 邏輯,獨立放這避免兩個 tsx 互相 import。
const INJECTABLE_MEMORY_TYPES = [
  "voice_dict",
  "preference",
  "user_identity",
  "project",
  "reference",
  "skill_outcome",
];

function ConfigMemoryTypeChips({
  value,
  onChange,
}: {
  value: string[];
  onChange: (next: string[]) => void;
}) {
  const toggle = (t: string) => {
    if (value.includes(t)) onChange(value.filter((x) => x !== t));
    else onChange([...value, t]);
  };
  return (
    <div className="mori-skill-chips">
      {INJECTABLE_MEMORY_TYPES.map((t) => (
        <button
          key={t}
          type="button"
          className={`mori-skill-chip ${value.includes(t) ? "on" : ""}`}
          onClick={() => toggle(t)}
        >
          {value.includes(t) ? "✓ " : ""}{t}
        </button>
      ))}
    </div>
  );
}

// Character pack picker — Floating section 內,讓 user 切換 / 列出角色。
// 換 active 後 emit "character-changed" 讓 FloatingMori 即時 re-fetch。
//
// 註:過去有「升級 4×4 placeholder」按鈕(`character_upgrade_pack_to_4x4`),
// 現在 Mori Sprite Studio 直接輸出 4×4 sheet,placeholder 升級不再需要,已砍。
function CharacterPicker() {
  const { t } = useTranslation();
  const [chars, setChars] = useState<CharacterEntry[]>([]);
  const [active, setActive] = useState<string>("mori");
  const [characterDir, setCharacterDir] = useState<string>("");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  const [importError, setImportError] = useState<string | null>(null);
  const [pending, setPending] = useState<MoriArtifact | null>(null);

  const refresh = async () => {
    try {
      const list = await invoke<CharacterEntry[]>("character_list");
      setChars(list);
      const [stem] = await invoke<[string, unknown]>("character_get_active");
      setActive(stem);
      setCharacterDir(await invoke<string>("character_dir"));
    } catch (e) {
      console.error("CharacterPicker refresh", e);
    }
  };

  useEffect(() => {
    refresh();
  }, []);

  const onSelect = async (stem: string) => {
    setBusy(true);
    setMsg(null);
    try {
      await invoke("character_set_active", { stem });
      setActive(stem);
      await emit("character-changed");
      setMsg(t("config_tab.rows.char_switch_ok", { stem }));
      setTimeout(() => setMsg(null), 2000);
    } catch (e: any) {
      setMsg(t("config_tab.rows.char_switch_fail", { e: String(e) }));
    } finally {
      setBusy(false);
    }
  };

  const onPickFile = async () => {
    const selected = await openDialog({
      multiple: false,
      filters: [{ name: "Mori character pack", extensions: ["zip", "moripack"] }],
    });
    if (!selected || typeof selected !== "string") return;
    setImportError(null);
    try {
      const artifact = await invoke<MoriArtifact>("inspect_artifact", { path: selected });
      setPending(artifact); // 顯示可見、可取消的 handoff 確認，先不動 vault/角色
    } catch (e: any) {
      setImportError(String(e));
    }
  };

  const onConfirmImport = async () => {
    if (!pending) return;
    setImporting(true);
    setImportError(null);
    try {
      const entry = await invoke<CharacterEntry>("character_pack_import_zip", {
        zipPath: pending.path,
      });
      await refresh();
      setActive(entry.stem);
      setMsg(`✅ 已匯入:${entry.display_name} by ${entry.author}`);
      setTimeout(() => setMsg(null), 4000);
      setPending(null);
    } catch (e: any) {
      setImportError(String(e));
    } finally {
      setImporting(false);
    }
  };

  const onCancelImport = () => {
    setPending(null);
    setImportError(null);
  };

  const onOpenSpriteStudio = () => {
    invoke("open_external_url", { url: MORI_SPRITE_STUDIO_URL }).catch((e) => {
      setImportError(`開啟 Mori Sprite Studio 失敗:${String(e)}`);
    });
  };

  const onExport = async (stem: string, displayName: string) => {
    const dest = await saveDialog({
      defaultPath: `${stem}.moripack.zip`,
      filters: [{ name: "Mori character pack", extensions: ["zip", "moripack"] }],
    });
    if (!dest || typeof dest !== "string") return;
    try {
      await invoke("character_export", { stem, dest });
      setMsg(`✅ 已匯出 ${displayName}`);
      setTimeout(() => setMsg(null), 4000);
    } catch (e: any) {
      setImportError(`匯出失敗:${String(e)}`);
    }
  };

  const onDeletePack = async (stem: string, displayName: string) => {
    if (!confirm(`刪除角色包「${displayName}」?會移除整個資料夾,無法復原。`)) return;
    try {
      await invoke("character_delete", { stem });
      await refresh();
      setMsg(`🗑 已刪除 ${displayName}`);
      setTimeout(() => setMsg(null), 3000);
    } catch (e: any) {
      setImportError(`刪除失敗:${String(e)}`);
    }
  };

  return (
    <>
      <FormRow
        label="character"
        hint={`${t("config_tab.rows.char_pack_hint")}${characterDir}`}
      >
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <Select
            value={active}
            onChange={onSelect}
            options={chars.map((c) => ({
              value: c.stem,
              label: `${c.display_name}${c.author ? ` · ${c.author}` : ""}`,
            }))}
          />
          {(() => {
            const cur = chars.find((c) => c.stem === active);
            if (!cur) return null;
            return (
              <span style={{ color: "var(--c-text-muted)", fontSize: 12, whiteSpace: "nowrap" }}>
                {cur.author ? `by ${cur.author} · ` : ""}v{cur.version}
              </span>
            );
          })()}
        </div>
      </FormRow>
      <FormRow
        label="匯入"
        hint="從 Mori Sprite Studio 輸出的 .moripack.zip 匯入新角色包。"
      >
        <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
          <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
            <button className="mori-btn" onClick={onPickFile} disabled={importing || busy}>
              {importing ? "匯入中…" : "匯入 .moripack.zip"}
            </button>
            <button className="mori-btn ghost" onClick={onOpenSpriteStudio}>
              製作 moripack
            </button>
            {msg && <span style={{ fontSize: 12, opacity: 0.8 }}>{msg}</span>}
          </div>
          {pending && (
            <div
              style={{
                border: "1px solid var(--c-border)",
                borderRadius: 8,
                padding: 10,
                display: "flex",
                flexDirection: "column",
                gap: 8,
                fontSize: 12,
              }}
            >
              <div>
                Mori 認得這個檔案:<strong>角色包</strong>(<code>{pending.kind}</code>)
              </div>
              <div style={{ opacity: 0.8 }}>
                可見度:{pending.visibility} · 可做:{pending.suggested_actions.join(" → ")}
              </div>
              <div style={{ opacity: 0.6, wordBreak: "break-all" }}>{pending.path}</div>
              <div style={{ display: "flex", gap: 8 }}>
                <button className="mori-btn" onClick={onConfirmImport} disabled={importing}>
                  {importing ? "匯入中…" : "確認匯入並套用"}
                </button>
                <button className="mori-btn ghost" onClick={onCancelImport} disabled={importing}>
                  取消
                </button>
              </div>
            </div>
          )}
          {importError && (
            <div style={{ color: "rgba(255, 160, 160, 0.95)", fontSize: 12 }}>
              ❌ 匯入失敗:{importError}
            </div>
          )}
        </div>
      </FormRow>
      <FormRow
        label="管理"
        hint="匯出成 .moripack.zip 可備份/分享;刪除會移除整包(使用中與內建 mori 不能刪)。"
      >
        <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
          {chars.map((c) => {
            const isActive = c.stem === active;
            const isDefault = c.stem === "mori";
            return (
              <div key={c.stem} style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13 }}>
                <span style={{ flex: 1 }}>
                  {c.display_name}
                  {c.author ? <span style={{ opacity: 0.6 }}> · by {c.author}</span> : null}
                  {isActive ? <span style={{ opacity: 0.6 }}> · 使用中</span> : null}
                </span>
                <button className="mori-btn small ghost" onClick={() => onExport(c.stem, c.display_name)}>
                  匯出
                </button>
                <button
                  className="mori-btn small ghost"
                  onClick={() => onDeletePack(c.stem, c.display_name)}
                  disabled={isActive || isDefault}
                  title={isActive ? "使用中,先切換再刪" : isDefault ? "內建角色不能刪" : "刪除"}
                >
                  ✕
                </button>
              </div>
            );
          })}
        </div>
      </FormRow>
    </>
  );
}

const ALL_SUBTAB_IDS: SubTabId[] = [
  "quick", "llm", "voice", "appearance", "hotkey", "x11", "annuli", "corrections", "notifications", "raw",
];

// ── Wake-ack 音效設定(Phase 3A.1.2)──────────────────────────────────────
//
// Listening mode 下 wake event 觸發後播的應答音。內建 5 個 bundled .wav 解壓到
// `~/.mori/wakeword/sounds/wake-ack-alternates/`,user 可:
//   - 點 [使用] 切換當前播的檔
//   - 點 ▶ 試聽
//   - 上傳自己錄的 .wav
//   - toggle 全部關掉

type WakeAckAlternate = {
  filename: string;
  size_bytes: number;
  is_active: boolean;
  is_bundled: boolean;
};

type WakeAckStatus = {
  enabled: boolean;
  active_filename: string | null;
  custom_path: string | null;
  alternates: WakeAckAlternate[];
};

// WakeAckSection 需要 cfg + applyPatch 才能讓「啟用」toggle 走 form 的 dirty
// tracking(不然 toggle 不會 enable 儲存按鈕)。其他檔案操作(set_active /
// upload / delete)仍走 IPC,因為它們牽涉檔案系統。
type WakeAckSectionProps = {
  cfg: AnyObj;
  applyPatch: (mutator: (c: AnyObj) => void) => void;
};

function WakeAckSection({ cfg, applyPatch }: WakeAckSectionProps) {
  // i18n keys 之後補,目前 hardcode 中文(跟其他 hardcode 的 hint 一樣)
  const [status, setStatus] = useState<WakeAckStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const fileInputRef = React.useRef<HTMLInputElement>(null);

  const refresh = async () => {
    try {
      const s = await invoke<WakeAckStatus>("wake_ack_status");
      setStatus(s);
    } catch (e) {
      console.error("wake_ack_status", e);
      setMsg(`讀失敗:${String(e)}`);
    }
  };

  useEffect(() => {
    refresh();
  }, []);

  const flashMsg = (m: string) => {
    setMsg(m);
    setTimeout(() => setMsg(null), 2500);
  };

  const onUse = async (filename: string) => {
    setBusy(true);
    try {
      await invoke("wake_ack_set_active", { filename });
      await refresh();
      flashMsg(`已切換到 ${filename}`);
    } catch (e) {
      flashMsg(`切換失敗:${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const onPreview = async (filename: string | null) => {
    try {
      await invoke("wake_ack_preview", { filename });
    } catch (e) {
      flashMsg(`試聽失敗:${String(e)}`);
    }
  };

  const onDelete = async (filename: string) => {
    if (!confirm(`刪除 ${filename}?(只能刪自己上傳的,內建檔不會被刪)`)) return;
    setBusy(true);
    try {
      await invoke("wake_ack_delete_alternate", { filename });
      await refresh();
      flashMsg(`已刪除 ${filename}`);
    } catch (e) {
      flashMsg(`刪除失敗:${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  // 「啟用」改走 applyPatch — 跟其他 form 欄位一致,動到會 enable 儲存按鈕。
  // (不再 call wake_ack_set_enabled IPC,Save 統一寫 config.json)
  const onToggleEnabled = (enabled: boolean) => {
    applyPatch((c) => {
      const lm = ensureSubObj(c, "listening_mode");
      lm.wake_ack_enabled = enabled;
    });
  };

  const onUpload = async (file: File) => {
    if (!file.name.toLowerCase().endsWith(".wav")) {
      flashMsg("只支援 .wav 檔");
      return;
    }
    setBusy(true);
    try {
      const buf = await file.arrayBuffer();
      const bytes = Array.from(new Uint8Array(buf));
      await invoke("wake_ack_upload", { filename: file.name, bytes });
      await refresh();
      flashMsg(`已上傳 ${file.name}`);
    } catch (e) {
      flashMsg(`上傳失敗:${String(e)}`);
    } finally {
      setBusy(false);
      if (fileInputRef.current) fileInputRef.current.value = "";
    }
  };

  if (!status) {
    return (
      <Section title="Wake-ack 應答音(Hey Mori 後播的回應)">
        <p style={{ opacity: 0.6, fontSize: 13 }}>載入中...</p>
      </Section>
    );
  }

  return (
    <Section
      title="Wake-ack 應答音"
      hint="Listening mode 下,Hey Mori 被偵測到後播這個音檔(讓你知道可以開始說話)。先放完再開麥克風,避免被 mic 收回去污染 STT。"
    >
      <FormRow label="啟用" hint="關掉就完全靜音(只看 floating Mori 動畫提示)。改動後按上方「儲存」才寫入 config.json。">
        <input
          type="checkbox"
          checked={Boolean((cfg.listening_mode?.wake_ack_enabled) ?? true)}
          onChange={(e) => onToggleEnabled(e.target.checked)}
        />
      </FormRow>

      <FormRow label="目前播的檔" hint={`實際播放路徑:~/.mori/wakeword/sounds/wake-ack.wav。「使用」按鈕會把選的檔覆蓋到那個固定路徑。${status.custom_path ? `\n config 有 wake_ack_path override:${status.custom_path}` : ""}`}>
        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
          <span style={{ fontFamily: "monospace", fontSize: 13 }}>
            {status.active_filename ?? "(未指定 — 用 wake-ack.wav 預設)"}
          </span>
          <button
            className="mori-btn small ghost"
            onClick={() => onPreview(null)}
            title="試聽當前播的檔"
          >
            ▶ 試聽
          </button>
        </div>
      </FormRow>

      <FormRow label="備選音檔" hint={`從這幾個 cp 過去 wake-ack.wav。內建檔不能刪,只能 override(可重新解壓)。自己錄/下載的 .wav 從下方上傳。`}>
        <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
          {status.alternates.length === 0 && (
            <span style={{ opacity: 0.6, fontSize: 13 }}>(無備選 — 重啟 mori-tauri 會解壓 5 個內建)</span>
          )}
          {status.alternates.map((alt) => (
            <div
              key={alt.filename}
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                padding: "4px 8px",
                background: alt.is_active ? "var(--mori-accent-bg, rgba(120,180,140,0.15))" : "transparent",
                borderRadius: 4,
              }}
            >
              <span
                style={{
                  fontFamily: "monospace",
                  fontSize: 13,
                  flex: 1,
                  fontWeight: alt.is_active ? 600 : 400,
                }}
              >
                {alt.is_active && "✓ "}
                {alt.filename}
                {alt.is_bundled && <span style={{ opacity: 0.5, fontSize: 11, marginLeft: 6 }}>內建</span>}
              </span>
              <span style={{ opacity: 0.5, fontSize: 11 }}>{(alt.size_bytes / 1024).toFixed(0)} KB</span>
              <button
                className="mori-btn small ghost"
                onClick={() => onPreview(alt.filename)}
                title="試聽"
                disabled={busy}
              >
                ▶
              </button>
              <button
                className="mori-btn small"
                onClick={() => onUse(alt.filename)}
                disabled={busy || alt.is_active}
                title={alt.is_active ? "已經是當前" : "設為當前播的檔"}
              >
                {alt.is_active ? "使用中" : "使用"}
              </button>
              {!alt.is_bundled && (
                <button
                  className="mori-btn small ghost"
                  onClick={() => onDelete(alt.filename)}
                  disabled={busy}
                  title="刪除(只能刪自己上傳的)"
                  style={{ color: "var(--mori-danger, #c66)" }}
                >
                  ✕
                </button>
              )}
            </div>
          ))}
        </div>
      </FormRow>

      <FormRow label="上傳自錄" hint="自己錄一段 .wav 當應答音(建議 0.5-1.5 秒,-16 LUFS 左右音量)">
        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
          <input
            ref={fileInputRef}
            type="file"
            accept=".wav,audio/wav,audio/x-wav"
            disabled={busy}
            onChange={(e) => {
              const f = e.target.files?.[0];
              if (f) onUpload(f);
            }}
          />
          {msg && <span style={{ fontSize: 12, opacity: 0.8 }}>{msg}</span>}
        </div>
      </FormRow>
    </Section>
  );
}

// ── Phase 3E:聲紋辨識(Speaker verification)──────────────────────────
//
// 啟用後 wake event 觸發 + STT 前先過 voice embedding 比對,別人聲音 silent
// reject。需先「錄音註冊我的聲音」(~30s) + DepsTab 裝 resemblyzer。

type SpeakerIdStatus = {
  enrolled: boolean;
  path: string;
  size_bytes: number;
  enabled: boolean;
  threshold: number;
};

type SpeakerIdSectionProps = {
  cfg: AnyObj;
  applyPatch: (mutator: (c: AnyObj) => void) => void;
};

const ENROLL_SAMPLE_TEXT = `嗨,我是 Mori 的使用者,我在錄音註冊我的聲音,讓 Mori 認得我。
Hey Mori,你今天好嗎?今天天氣不錯,陽光很好,我喜歡咖啡跟茶。
我來念幾種不同語氣的句子:這是平常講話,這是問句嗎?還有強調的時候!
最後 Hey Mori,我念完了。如果還沒到 30 秒,我就繼續隨便聊一下今天做了什麼,
工作如何,有沒有遇到什麼好玩的事,或者就重複念剛剛那段都可以,重點是別停。`;
const ENROLL_SECONDS = 30;

/** Recording modal with pulsing red dot + countdown + progress bar.
 *  純 JS 計時(SetInterval),不依賴後端 event。recording 實際在 Python 子進程
 *  跑,30 秒固定,modal 跟著計時一起跑,結束關閉。 */
function EnrollmentModal({
  open,
  onCancel,
}: {
  open: boolean;
  onCancel?: () => void;
}) {
  const [elapsed, setElapsed] = useState(0);
  // Phase 3 polish A2:接 Python script 真實 JSON event 給 modal 走精確進度,
  // setInterval 只當 fallback(Python 還沒開錄就先有畫面)。
  const [phase, setPhase] = useState<"recording" | "embedding" | "done">("recording");

  useEffect(() => {
    if (!open) {
      setElapsed(0);
      setPhase("recording");
      return;
    }
    const start = Date.now();
    // Fallback 計時器:Python event 還沒來時,先用秒數估
    const t = setInterval(() => {
      setElapsed((prev) => {
        const tick = (Date.now() - start) / 1000;
        // 若 event 已經給了較高 elapsed,don't regress
        return Math.max(prev, Math.min(ENROLL_SECONDS, tick));
      });
    }, 200);
    // 接 Tauri event:Python script 真實 progress
    const unlistenPromise = listen<{ event?: string; elapsed?: number }>(
      "speaker-id-enroll-progress",
      (e) => {
        const ev = e.payload.event;
        if (ev === "recording_progress" && typeof e.payload.elapsed === "number") {
          setElapsed(Math.min(ENROLL_SECONDS, e.payload.elapsed));
        } else if (ev === "recording_done") {
          setElapsed(ENROLL_SECONDS);
          setPhase("embedding");
        } else if (ev === "embedding_done") {
          setPhase("done");
        }
      },
    );
    return () => {
      clearInterval(t);
      unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, [open]);
  if (!open) return null;
  const pct = phase === "embedding" ? 100 : (elapsed / ENROLL_SECONDS) * 100;
  const remaining = Math.max(0, ENROLL_SECONDS - elapsed);
  return createPortal(
    <div className="mori-modal-backdrop">
      <style>{`
        @keyframes mori-rec-pulse {
          0%, 100% { transform: scale(1); opacity: 0.95; box-shadow: 0 0 0 0 rgba(220,60,60,0.7); }
          50% { transform: scale(1.18); opacity: 1; box-shadow: 0 0 0 16px rgba(220,60,60,0); }
        }
        .mori-enroll-modal {
          width: min(92%, 640px);
          background: var(--c-surface-bg);
          color: var(--c-text);
          border: 1px solid var(--c-border-strong);
          border-radius: 12px;
          padding: 22px 24px;
          box-shadow: 0 12px 40px rgba(0,0,0,0.55);
        }
        .mori-enroll-header {
          display: flex; align-items: center; gap: 12px; margin-bottom: 14px;
        }
        .mori-enroll-rec-dot {
          width: 16px; height: 16px; background: #dc3c3c; border-radius: 50%;
          animation: mori-rec-pulse 1.2s ease-in-out infinite;
        }
        .mori-enroll-title { margin: 0; font-size: 17px; color: var(--c-text); }
        .mori-enroll-script {
          padding: 12px 14px;
          background: var(--c-input-bg);
          color: var(--c-text);
          border: 1px solid var(--c-border);
          border-radius: 6px;
          font-size: 14px;
          line-height: 1.85;
          white-space: pre-wrap;
          margin-bottom: 14px;
          max-height: 220px;
          overflow-y: auto;
        }
        .mori-enroll-progress-text {
          display: flex; justify-content: space-between;
          font-size: 13px; color: var(--c-text); margin-bottom: 6px;
        }
        .mori-enroll-progress-track {
          height: 8px;
          background: var(--c-input-bg);
          border: 1px solid var(--c-border);
          border-radius: 4px;
          overflow: hidden;
          margin-bottom: 12px;
        }
        .mori-enroll-progress-fill {
          height: 100%;
          background: linear-gradient(90deg, var(--c-forest, #6a8c5a) 0%, var(--c-forest-light, #8db077) 100%);
          transition: width 0.1s linear;
        }
        .mori-enroll-hint {
          font-size: 12px;
          color: var(--c-text-muted);
          line-height: 1.6;
          margin: 0 0 12px 0;
        }
        .mori-enroll-footer { text-align: right; }
      `}</style>
      <div className="mori-enroll-modal">
        <div className="mori-enroll-header">
          <div className="mori-enroll-rec-dot" />
          <h3 className="mori-enroll-title">
            {phase === "recording" && "錄音中 — 請念出下方文字"}
            {phase === "embedding" && "錄音完成 — 計算聲紋中..."}
            {phase === "done" && "✓ 聲紋註冊完成"}
          </h3>
        </div>

        <div className="mori-enroll-script">{ENROLL_SAMPLE_TEXT}</div>

        <div className="mori-enroll-progress-text">
          <span>已錄 <strong>{elapsed.toFixed(1)}s</strong> / {ENROLL_SECONDS}s</span>
          <span>剩餘 <strong>{remaining.toFixed(1)}s</strong></span>
        </div>
        <div className="mori-enroll-progress-track">
          <div className="mori-enroll-progress-fill" style={{ width: `${pct}%` }} />
        </div>

        <p className="mori-enroll-hint">
          💡 念完還沒滿就<strong>繼續隨意聊</strong>(今天 / 工作 / 任何)或重複範本。
          <strong>別停</strong>。中間靜音會被 VAD 砍掉,降低 embedding 品質。
        </p>

        {onCancel && elapsed < ENROLL_SECONDS && (
          <div className="mori-enroll-footer">
            <button className="mori-btn small ghost" onClick={onCancel}>
              取消(放棄這次)
            </button>
          </div>
        )}
      </div>
    </div>,
    document.body,
  );
}

function SpeakerIdSection({ cfg, applyPatch }: SpeakerIdSectionProps) {
  const [status, setStatus] = useState<SpeakerIdStatus | null>(null);
  const [enrolling, setEnrolling] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);

  const refresh = async () => {
    try {
      const s = await invoke<SpeakerIdStatus>("speaker_id_status");
      setStatus(s);
    } catch (e) {
      console.error("speaker_id_status", e);
    }
  };

  useEffect(() => {
    refresh();
  }, []);

  const flashMsg = (m: string) => {
    setMsg(m);
    setTimeout(() => setMsg(null), 4000);
  };

  const onEnroll = async () => {
    if (
      !confirm(
        `準備錄音 30 秒註冊聲紋。\n\n按下確定後會跳出讀稿視窗,跟著念就好。\n\n要點:\n• 自然語速,不要朗讀腔\n• 念完還沒 30 秒 → 繼續隨意聊或重複範本(別停)\n• 跟實際叫 Mori 時同麥克風距離\n• 多種語氣(平淡 / 問句 / 強調)`
      )
    )
      return;
    setEnrolling(true);
    try {
      await invoke("speaker_id_enroll", { seconds: 30 });
      await refresh();
      flashMsg("✓ 聲紋註冊完成");
    } catch (e) {
      flashMsg(`註冊失敗:${String(e)}`);
    } finally {
      setEnrolling(false);
    }
  };

  const onClear = async () => {
    if (!confirm("清除已註冊的聲紋?清除後 wake event 不會 gate(任何人都能叫 Mori)。")) return;
    try {
      await invoke("speaker_id_clear");
      await refresh();
      flashMsg("✓ 已清除");
    } catch (e) {
      flashMsg(`清除失敗:${String(e)}`);
    }
  };

  return (
    <>
    <EnrollmentModal open={enrolling} />
    <Section
      title="聲紋辨識(只認你,Phase 3E)"
      hint="啟用後 wake event 觸發、user 講完之後,先用 resemblyzer 比對聲紋。只有 enrolled user 的聲音通過,別人 silent reject。需先在 Deps 頁裝「聲紋辨識 runtime」(~100MB)+ 點下方錄音註冊一次。預設 OFF。"
    >
      <FormRow label="enabled" hint="OFF → 任何人都能叫 Mori(現有行為)。ON → 只認你。沒 enrolled 就 ON 也不會 gate(避免鎖死)。每次 wake 多 ~200-500ms 延遲跑 embedding 比對。">
        <input
          type="checkbox"
          checked={Boolean(cfg.speaker_id?.enabled)}
          onChange={(e) =>
            applyPatch((c) => {
              const s = ensureSubObj(c, "speaker_id");
              s.enabled = e.target.checked;
            })
          }
        />
      </FormRow>
      <FormRow label="threshold" hint="Cosine similarity 0~1,越高越嚴(只認跟 enrollment 高度相似的聲音)。預設 0.7。同一人不同日 / 感冒 / 距離 mic 不同會掉到 0.65-0.75,設太高容易擋掉自己。設太低(<0.55)別人也通過。建議從 0.7 開始,實測微調。">
        <input
          type="number"
          min={0.3}
          max={0.99}
          step={0.05}
          value={Number(cfg.speaker_id?.threshold ?? 0.7)}
          onChange={(e) =>
            applyPatch((c) => {
              const s = ensureSubObj(c, "speaker_id");
              const n = Number(e.target.value);
              s.threshold = Number.isFinite(n) ? Math.max(0.3, Math.min(0.99, n)) : 0.7;
            })
          }
        />
      </FormRow>
      {!status?.enrolled && (
        <div
          style={{
            margin: "8px 12px",
            padding: 10,
            background: "var(--mori-accent-bg, rgba(120,180,140,0.08))",
            borderLeft: "3px solid var(--mori-forest, #6a8c5a)",
            borderRadius: 4,
            fontSize: 12,
            lineHeight: 1.6,
          }}
        >
          <strong>📖 30 秒讀稿範本</strong>(按開始後唸這段,或自由發揮類似長度):
          <pre
            style={{
              margin: "6px 0 4px 0",
              padding: 8,
              background: "rgba(0,0,0,0.05)",
              borderRadius: 3,
              whiteSpace: "pre-wrap",
              fontFamily: "inherit",
              fontSize: 12,
            }}
          >
{`嗨,我是 Mori 的使用者,我在錄音註冊我的聲音。
Hey Mori,你好嗎?今天天氣不錯,我喜歡咖啡跟茶。
我來念幾種不同語氣的句子:這是平常講話,這是問句嗎?
還有強調的時候!Hey Mori,辨識完成。`}
          </pre>
          <strong>準確訣竅:</strong>自然語速 / 中間別長停頓 / 跟實際叫 Mori 同麥克風距離 / 含「平淡 + 問句 + 強調」多種語氣。
        </div>
      )}
      <FormRow label="" hint={status?.enrolled ? `已註冊:${status.path}(${status.size_bytes} bytes)` : "尚未註冊 — 按下方錄音 30 秒"}>
        <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <button
            className="mori-btn"
            onClick={onEnroll}
            disabled={enrolling}
            title="錄 30 秒講話,抽聲紋當作識別基準"
          >
            {enrolling ? "錄音中..." : status?.enrolled ? "🎙 重新註冊" : "🎙 錄音註冊我的聲音"}
          </button>
          {status?.enrolled && (
            <button
              className="mori-btn small ghost"
              onClick={onClear}
              disabled={enrolling}
              style={{ color: "var(--mori-danger, #c66)" }}
            >
              ✕ 清除
            </button>
          )}
          {msg && <span style={{ fontSize: 12, opacity: 0.8 }}>{msg}</span>}
        </div>
      </FormRow>
      {!status?.enrolled && cfg.speaker_id?.enabled && (
        <p style={{ fontSize: 12, opacity: 0.7, padding: "4px 12px", color: "var(--mori-warn, #d80)" }}>
          ⚠ enabled 但還沒 enrolled — wake event 不會 gate(任何人都能用)。先按上方錄音註冊。
        </p>
      )}
    </Section>
    </>
  );
}

function ConfigTab({
  pendingSubTab,
  onSubTabApplied,
}: {
  pendingSubTab?: string | null;
  onSubTabApplied?: () => void;
} = {}) {
  const { t } = useTranslation();
  const [raw, setRaw] = useState<string>("");
  const [orig, setOrig] = useState<string>("");
  // 5R-followup-4: sub-tab IA。raw 也是其中一個 sub-tab(取代舊的
  // form / raw 二選一 toggle)。
  const [subTab, setSubTab] = useState<SubTabId>("quick");
  // 接 MainShell 傳來的 pendingSubTab(其他 tab 用 emit("mori-nav") 跳過來時用)
  useEffect(() => {
    if (pendingSubTab && (ALL_SUBTAB_IDS as string[]).includes(pendingSubTab)) {
      setSubTab(pendingSubTab as SubTabId);
      onSubTabApplied?.();
    }
  }, [pendingSubTab, onSubTabApplied]);
  // X11 session 偵測 — 用來條件 render「X11 only」sub-tab(Wayland 看不到)
  const [isX11, setIsX11] = useState(false);
  // Hotkey sub-tab 上的 session 標籤 + Wayland 提示文案要看實際 session type:
  // "x11" | "wayland" | "linux-other" | "non-linux"。
  const [sessionType, setSessionType] = useState<string>("non-linux");
  useEffect(() => {
    invoke<boolean>("is_x11_session").then(setIsX11).catch(() => {});
    invoke<string>("linux_session_type").then(setSessionType).catch(() => {});
  }, []);
  const defaultBackplate = isX11 ? "logo" : "plain";
  const [status, setStatus] = useState<SaveStatus>({ kind: "idle" });
  const [error, setError] = useState<string | null>(null);

  // corrections.md 同一頁編
  const [corrText, setCorrText] = useState<string>("");
  const [corrOrig, setCorrOrig] = useState<string>("");
  const [corrStatus, setCorrStatus] = useState<SaveStatus>({ kind: "idle" });

  // 通知區段 — 2026-05-22 新增(Task 11)
  // i18n follow-up:目前 inline 中文字串,對齊本檔其他 hardcode 中文 section 的 pattern。
  type NotificationConfig = {
    popup_enabled: boolean;
    os_notification_enabled: boolean;
  };
  const [notifCfg, setNotifCfg] = useState<NotificationConfig>({
    popup_enabled: true,
    os_notification_enabled: true,
  });
  useEffect(() => {
    invoke<NotificationConfig>("get_notification_config")
      .then(setNotifCfg)
      .catch((e) => console.warn("get_notification_config failed", e));
  }, []);
  const saveNotif = async (next: NotificationConfig) => {
    setNotifCfg(next);
    try {
      await invoke("set_notification_config", { cfg: next });
    } catch (e) {
      console.error("set_notification_config failed", e);
      alert(`儲存失敗:${e}`);
    }
  };

  // correction_audit config(Task 11)
  type CorrectionAuditConfig = {
    enabled: boolean;
    provider: string;
    model: string;
  };
  const [auditCfg, setAuditCfg] = useState<CorrectionAuditConfig>({
    enabled: true,
    provider: "groq",
    model: "openai/gpt-oss-120b",
  });

  // correction_substitute config — deterministic string replace toggle
  type CorrectionSubstituteConfig = {
    enabled: boolean;
  };
  const [substituteCfg, setSubstituteCfg] = useState<CorrectionSubstituteConfig>({
    enabled: true,
  });

  useEffect(() => {
    invoke<string>("config_read")
      .then((t) => { setRaw(t); setOrig(t); })
      .catch((e) => setError(`load config.json: ${e}`));
    invoke<string>("corrections_read")
      .then((t) => { setCorrText(t); setCorrOrig(t); })
      .catch(() => {
        setCorrText("# Mori STT 校正表\n\n# 看到左邊 → 改成右邊\n# 例:modem -> Markdown\n\n");
      });
    invoke<CorrectionAuditConfig>("get_correction_audit_config")
      .then(setAuditCfg)
      .catch((e) => console.warn("get_correction_audit_config failed", e));
    invoke<CorrectionSubstituteConfig>("get_correction_substitute_config")
      .then(setSubstituteCfg)
      .catch((e) => console.warn("get_correction_substitute_config failed", e));
  }, []);

  const saveAudit = async (next: CorrectionAuditConfig) => {
    setAuditCfg(next);
    try {
      await invoke("set_correction_audit_config", { cfg: next });
    } catch (e) {
      console.error("set_correction_audit_config failed", e);
      alert(`儲存失敗:${e}`);
    }
  };

  const saveSubstitute = async (next: CorrectionSubstituteConfig) => {
    setSubstituteCfg(next);
    try {
      await invoke("set_correction_substitute_config", { cfg: next });
    } catch (e) {
      alert(`儲存失敗:${e}`);
    }
  };

  // Parse raw JSON for form view(失敗則保留 form 為 default,raw view 顯紅框)
  const cfg: AnyObj = useMemo(() => {
    try { return JSON.parse(raw || "{}"); } catch { return {}; }
  }, [raw]);

  // raw view 的 JSON syntax 即時驗證
  const rawError = useMemo<string | null>(() => {
    if (!raw.trim()) return null;
    try { JSON.parse(raw); return null; } catch (e: any) { return e.message; }
  }, [raw]);

  // 從目前 cfg + patch 序列化回 raw。
  // 用 functional setState 避免 batched state 看到 stale raw closure。
  const applyPatch = (patch: (cfg: AnyObj) => void) => {
    setRaw((currentRaw) => {
      const next = JSON.parse(currentRaw || "{}");
      patch(next);
      return JSON.stringify(next, null, 2);
    });
  };

  const apiKeysRows: Array<{ k: string; v: string }> = useMemo(() => {
    const keys = cfg.api_keys;
    if (!keys || typeof keys !== "object") return [];
    return Object.entries(keys).map(([k, v]) => ({ k, v: String(v ?? "") }));
  }, [cfg]);

  const setApiKeys = (rows: Array<{ k: string; v: string }>) => {
    applyPatch((c) => {
      const obj: AnyObj = {};
      rows.forEach((r) => {
        if (r.k.trim()) obj[r.k.trim()] = r.v;
      });
      if (Object.keys(obj).length === 0) {
        delete c.api_keys;
      } else {
        c.api_keys = obj;
      }
    });
  };

  const routingSkillsRows: Array<{ k: string; v: string }> = useMemo(() => {
    const skills = cfg.routing?.skills;
    if (!skills || typeof skills !== "object") return [];
    return Object.entries(skills).map(([k, v]) => ({ k, v: String(v ?? "") }));
  }, [cfg]);

  const setRoutingSkills = (rows: Array<{ k: string; v: string }>) => {
    applyPatch((c) => {
      const r = ensureSubObj(c, "routing");
      const obj: AnyObj = {};
      rows.forEach((row) => {
        if (row.k.trim() && row.v.trim()) obj[row.k.trim()] = row.v.trim();
      });
      if (Object.keys(obj).length === 0) {
        delete r.skills;
        if (Object.keys(r).length === 0) delete c.routing;
      } else {
        r.skills = obj;
      }
    });
  };

  const saveConfig = async () => {
    if (rawError) { setStatus({ kind: "err", message: `JSON: ${rawError}` }); return; }
    const hotkeys = JSON.parse(raw)?.hotkeys;
    const problem = pasteLastProblem(
      getStr(hotkeys, "paste_last", "Ctrl+Alt+V"),
      getStr(hotkeys, "toggle", "Ctrl+Alt+Space"),
    );
    // 只擋使用者自己填的值:預設值撞鍵時後端會略過那一鍵,不該擋住整份設定存檔。
    if (problem && hotkeys?.paste_last) {
      setStatus({ kind: "err", message: t(`config_tab.rows.paste_last_${problem}`) });
      return;
    }
    setStatus({ kind: "saving" });
    try {
      await invoke("config_write", { text: raw });
      setOrig(raw);
      // C — annuli 熱重載:任何 config 存檔後都 invoke 一下,後端會比對 annuli
      // 子樹有沒有變、要不要重建 client。失敗不擋存檔流程,只 console warn。
      try {
        const msg = await invoke<string>("annuli_reload");
        console.info("[annuli] reload OK:", msg);
      } catch (e) {
        console.warn("[annuli] reload failed (config 還是有存):", e);
      }
      setStatus({ kind: "ok" });
      setTimeout(() => setStatus({ kind: "idle" }), 2500);
    } catch (e: any) {
      setStatus({ kind: "err", message: String(e) });
    }
  };

  const saveCorrections = async () => {
    const problems = correctionProblems(corrText);
    if (problems.length > 0) {
      setCorrStatus({ kind: "err", message: problems.slice(0, 3).join(";") });
      return;
    }
    setCorrStatus({ kind: "saving" });
    try {
      await invoke("corrections_write", { text: corrText });
      setCorrOrig(corrText);
      setCorrStatus({ kind: "ok" });
      setTimeout(() => setCorrStatus({ kind: "idle" }), 2500);
    } catch (e: any) {
      setCorrStatus({ kind: "err", message: String(e) });
    }
  };

  const dirty = raw !== orig;
  const corrDirty = corrText !== corrOrig;

  // 5R-followup-4: Sub-tab IA — 把 sections 按使用者心智模型分組,不再
  // 全部塞在一條 form 裡 scroll 累。X11 sub-tab 條件 render。
  const subTabs: SubTabSpec[] = [
    { id: "quick", label: t("config_tab.subtabs.quick"), Icon: IconHome },
    { id: "llm", label: t("config_tab.subtabs.llm"), Icon: IconCloud },
    { id: "voice", label: t("config_tab.subtabs.voice"), Icon: IconVoiceMic },
    { id: "appearance", label: t("config_tab.subtabs.appearance"), Icon: IconTree },
    { id: "hotkey", label: t("config_tab.subtabs.hotkey"), Icon: IconKeyboard },
    ...(isX11 ? [{ id: "x11" as SubTabId, label: t("config_tab.subtabs.x11"), Icon: IconKeyboard }] : []),
    { id: "annuli" as SubTabId, label: t("config_tab.subtabs.annuli"), Icon: IconAnnuli },
    { id: "corrections" as SubTabId, label: t("config_tab.subtabs.corrections"), Icon: IconClipboard },
    // i18n follow-up:通知 sub-tab label 暫用 inline 中文
    { id: "notifications" as SubTabId, label: "通知", Icon: IconLightning },
    { id: "raw", label: t("config_tab.subtabs.raw"), Icon: IconPencil },
  ];

  return (
    <div className="mori-tab mori-tab-config">
      <h2 className="mori-tab-title">{t("config_tab.title")}</h2>

      {error && <div className="mori-config-error">{error}</div>}

      {/* Sticky save bar — 一個位置存所有 config.json fields。corrections.md
          有獨立 save 在它自己 sub-tab。 */}
      <div className="mori-config-savebar">
        <span className="mori-config-savebar-hint">
          {t("config_tab.savebar_hint")}
        </span>
        <StatusBadge status={status} />
        <button
          className="mori-btn"
          onClick={() => setRaw(orig)}
          disabled={!dirty}
        >{t("common.revert")}</button>
        <button
          className="mori-btn primary"
          onClick={saveConfig}
          disabled={!dirty || !!rawError}
          title="config.json"
        >{t("common.save")}</button>
      </div>

      <div className="mori-config-layout">
        <SubTabNav
          active={subTab}
          onChange={setSubTab}
          tabs={subTabs}
          dirtyJson={!!rawError}
        />
        <div className="mori-config-content">
          {/* ── Quick setup ─────────────────────────────── */}
          {subTab === "quick" && <>
          <Section
            title={t("config_tab.sections.quick_provider")}
            hint={t("config_tab.sections.quick_provider_hint")}
          >
            <FormRow label="provider" hint={t("config_tab.rows.hint_quick_provider")}>
              <Select
                value={getStr(cfg, "provider", "groq")}
                onChange={(v) => applyPatch((c) => setStrOrUndef(c, "provider", v))}
                options={[
                  ...KNOWN_PROVIDERS,
                  ...Object.keys(cfg.providers ?? {}).filter((n) => !PROVIDER_SCHEMAS[n]),
                ].map((p) => ({ value: p, label: p }))}
              />
            </FormRow>
            <FormRow label="stt_provider" hint={t("config_tab.rows.hint_quick_stt")}>
              <Select
                value={getStr(cfg, "stt_provider", "groq")}
                onChange={(v) => applyPatch((c) => setStrOrUndef(c, "stt_provider", v))}
                options={STT_PROVIDERS.map((p) => ({ value: p, label: p }))}
              />
            </FormRow>
          </Section>

          <Section
            title={t("config_tab.sections.quick_apikeys")}
            hint={t("config_tab.sections.quick_apikeys_hint")}
          >
            <KvTable
              rows={apiKeysRows}
              setRows={setApiKeys}
              keyPlaceholder="GEMINI_API_KEY"
              valuePlaceholder="key 值"
              valueIsSecret
            />
          </Section>
          </>}

          {/* ── LLM / Provider ──────────────────────────── */}
          {subTab === "llm" && <>
          <Section
            title={t("config_tab.sections.llm_providers")}
            hint={t("config_tab.sections.llm_providers_hint")}
          >
            {/* Render order: 先 schema 已知的(維持固定順序), 再 config 裡有但 schema 沒收錄的(自訂)*/}
            {(() => {
              const customs = Object.keys(cfg.providers ?? {}).filter(
                (n) => !PROVIDER_SCHEMAS[n],
              );
              const all = [...KNOWN_PROVIDERS, ...customs];
              return all.map((name) => {
                const schema = PROVIDER_SCHEMAS[name];
                const onPatch = (patch: (provider: AnyObj) => void) =>
                  applyPatch((c) => {
                    const p = ensureSubObj(c, "providers");
                    const sub = ensureSubObj(p, name);
                    patch(sub);
                  });
                if (schema) {
                  return (
                    <ProviderCard
                      key={name}
                      name={name}
                      cfg={cfg.providers?.[name]}
                      fields={schema.fields}
                      hint={schema.topHintKey ? t(schema.topHintKey) : undefined}
                      onPatch={onPatch}
                    />
                  );
                }
                return (
                  <CustomProviderCard
                    key={name}
                    name={name}
                    cfg={cfg.providers?.[name]}
                    onPatch={onPatch}
                    onDelete={() =>
                      applyPatch((c) => {
                        const p = ensureSubObj(c, "providers");
                        delete p[name];
                      })
                    }
                  />
                );
              });
            })()}
            <AddProviderButton
              existingNames={[
                ...KNOWN_PROVIDERS,
                ...Object.keys(cfg.providers ?? {}),
              ]}
              onAdd={(name) =>
                applyPatch((c) => {
                  const p = ensureSubObj(c, "providers");
                  ensureSubObj(p, name);
                })
              }
            />
          </Section>

          <Section
            title={t("config_tab.sections.llm_routing")}
            hint={t("config_tab.sections.llm_routing_hint")}
          >
            <FormRow label="agent" hint={t("config_tab.rows.hint_llm_routing_agent")}>
              <Select
                value={cfg.routing?.agent ?? ""}
                allowEmpty
                emptyLabel="(同 provider)"
                onChange={(v) =>
                  applyPatch((c) => {
                    const r = ensureSubObj(c, "routing");
                    if (v === "") {
                      delete r.agent;
                      if (Object.keys(r).length === 0) delete c.routing;
                    } else {
                      r.agent = v;
                    }
                  })
                }
                options={[
                  ...KNOWN_PROVIDERS,
                  ...Object.keys(cfg.providers ?? {}).filter((n) => !PROVIDER_SCHEMAS[n]),
                ].map((p) => ({ value: p, label: p }))}
              />
            </FormRow>
            <FormRow label="skills" hint={t("config_tab.rows.hint_llm_routing_skills")}>
              <KvTable
                rows={routingSkillsRows}
                setRows={setRoutingSkills}
                keyPlaceholder="translate / polish / summarize ..."
                valuePlaceholder="groq / claude-cli ..."
              />
            </FormRow>
          </Section>
          </>}

          {/* ── Voice input ────────────────────────────── */}
          {subTab === "voice" && <>
          <Section
            title={t("config_tab.sections.voice_input")}
            hint={t("config_tab.sections.voice_input_hint")}
          >
            <FormRow label="startup_mode" hint={t("config_tab.rows.hint_startup_mode")}>
              <Select
                value={cfg.startup_mode ?? "voice_input"}
                onChange={(v) =>
                  applyPatch((c) => {
                    c.startup_mode = v;
                  })
                }
                options={[
                  { value: "voice_input", label: "voice_input(dictation,啟動即可用)" },
                  { value: "agent", label: "agent(對話模式,跟 Mori 互動)" },
                  { value: "background", label: "background(假寐,麥克風關)" },
                ]}
              />
            </FormRow>
            <FormRow label="zh_variant" hint={t("config_tab.rows.hint_voice_zh_variant")}>
              <Select
                value={cfg.voice_input?.zh_variant ?? "tw"}
                onChange={(v) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    vi.zh_variant = v;
                  })
                }
                options={[
                  { value: "tw", label: "繁體(台灣)" },
                  { value: "cn", label: "簡體" },
                  { value: "none", label: "不轉換" },
                ]}
              />
            </FormRow>
            <FormRow label="cleanup_level" hint={t("config_tab.rows.hint_voice_cleanup")}>
              <Select
                value={cfg.voice_input?.cleanup_level ?? "smart"}
                onChange={(v) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    vi.cleanup_level = v;
                  })
                }
                options={[
                  { value: "smart", label: "smart" },
                  { value: "minimal", label: "minimal" },
                  { value: "none", label: "none" },
                ]}
              />
            </FormRow>
            <FormRow label="trim_silence_enabled" hint={t("config_tab.rows.hint_voice_trim_silence")}>
              <input
                type="checkbox"
                checked={cfg.voice_input?.trim_silence_enabled ?? true}
                onChange={(e) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    vi.trim_silence_enabled = e.target.checked;
                  })
                }
              />
            </FormRow>
            <FormRow label="trim_silence_min_ms" hint={t("config_tab.rows.hint_voice_trim_silence_min_ms")}>
              <input
                type="number"
                min={1}
                max={5000}
                step={50}
                value={Number(cfg.voice_input?.trim_silence_min_ms ?? 300)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    const n = Number(e.target.value);
                    vi.trim_silence_min_ms = Number.isFinite(n) ? Math.max(1, Math.min(5000, Math.round(n))) : 300;
                  })
                }
              />
            </FormRow>
            <FormRow label="trim_silence_threshold" hint={t("config_tab.rows.hint_voice_trim_silence_threshold")}>
              <input
                type="number"
                min={0.001}
                max={0.2}
                step={0.005}
                value={Number(cfg.voice_input?.trim_silence_threshold ?? 0.02)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    const n = Number(e.target.value);
                    vi.trim_silence_threshold = Number.isFinite(n) ? Math.max(0.001, Math.min(0.2, n)) : 0.02;
                  })
                }
              />
            </FormRow>
            <FormRow label="min_audio_rms" hint={t("config_tab.rows.hint_voice_min_audio_rms")}>
              <input
                type="number"
                min={0.001}
                max={0.2}
                step={0.001}
                value={Number(cfg.voice_input?.min_audio_rms ?? 0.012)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const vi = ensureSubObj(c, "voice_input");
                    const n = Number(e.target.value);
                    vi.min_audio_rms = Number.isFinite(n) ? Math.max(0.001, Math.min(0.2, n)) : 0.012;
                  })
                }
              />
            </FormRow>

            <FormRow
              label="inject_memory_types"
              hint={t("config_tab.rows.hint_voice_inject")}
            >
              <ConfigMemoryTypeChips
                value={Array.isArray(cfg.voice_input?.inject_memory_types)
                  ? cfg.voice_input!.inject_memory_types
                  : []}
                onChange={(next) =>
                  applyPatch((c) => {
                    const v = ensureSubObj(c, "voice_input");
                    if (next.length === 0) {
                      delete v.inject_memory_types;
                      if (Object.keys(v).length === 0) delete c.voice_input;
                    } else {
                      v.inject_memory_types = next;
                    }
                  })
                }
              />
            </FormRow>
          </Section>

          {/* ── Listening mode 偵測 + VAD silence-stop 設定 ── */}
          <Section
            title="Hey Mori 偵測 + 錄音"
            hint="Wake-word 偵測靈敏度 + Phase 3B 起的 VAD 自動停。預設 threshold 0.5 太敏感的話拉到 0.6~0.7。VAD 連續 silence_stop_secs 秒沒聲音自動停送 STT,max_record_secs 是安全兜底上限。"
          >
            <FormRow
              label="threshold"
              hint="偵測門檻(0.05~0.95)。越高越嚴格,越低越敏感(誤觸多)。預設 0.7。下游有 speaker_id + evaluator 兩層 filter 擋誤觸,wake 不必設太嚴(0.9+ 會漏掉輕聲 / 不清楚的「Hey Mori」)。"
            >
              <input
                type="number"
                min={0.05}
                max={0.95}
                step={0.05}
                value={Number(cfg.listening_mode?.threshold ?? 0.7)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const lm = ensureSubObj(c, "listening_mode");
                    const n = Number(e.target.value);
                    lm.threshold = Number.isFinite(n) ? Math.max(0.05, Math.min(0.95, n)) : 0.7;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="silence_stop_secs"
              hint="VAD 連續多久靜音算 user 講完了(自動 stop)。預設 1.5s。太短會打斷思考停頓,太長會空等。clamp 0.3~10s。"
            >
              <input
                type="number"
                min={0.3}
                max={10}
                step={0.1}
                value={Number(cfg.listening_mode?.silence_stop_secs ?? 1.5)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const lm = ensureSubObj(c, "listening_mode");
                    const n = Number(e.target.value);
                    lm.silence_stop_secs = Number.isFinite(n) ? Math.max(0.3, Math.min(10, n)) : 1.5;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="silence_threshold_rms"
              hint="VAD 靜音判定 threshold(Recorder level 0~1)。低於此值算靜音。預設 0.012(對齊 voice_input.min_audio_rms)。背景吵就拉高到 0.02~0.05。"
            >
              <input
                type="number"
                min={0.001}
                max={0.2}
                step={0.005}
                value={Number(cfg.listening_mode?.silence_threshold_rms ?? 0.012)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const lm = ensureSubObj(c, "listening_mode");
                    const n = Number(e.target.value);
                    lm.silence_threshold_rms = Number.isFinite(n) ? Math.max(0.001, Math.min(0.2, n)) : 0.012;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="max_record_secs"
              hint="安全上限(秒)— 正常 VAD 偵測到靜音就先停了,這只是 VAD 沒 fire 時的兜底(背景持續噪音 / user 一直「ah...」沒停)。預設 30 秒。clamp 2~120。"
            >
              <input
                type="number"
                min={2}
                max={120}
                step={1}
                value={Number(cfg.listening_mode?.max_record_secs ?? 30)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const lm = ensureSubObj(c, "listening_mode");
                    const n = Number(e.target.value);
                    lm.max_record_secs = Number.isFinite(n) ? Math.max(2, Math.min(120, Math.round(n))) : 30;
                  })
                }
              />
            </FormRow>
            <WakeWordModelPicker />
          </Section>

          {/* Wake-ack 應答音(獨立 Section,Phase 3A.1.2)*/}
          <WakeAckSection cfg={cfg} applyPatch={applyPatch} />

          {/* ── Phase 3E: 聲紋辨識(Speaker verification)── */}
          <SpeakerIdSection cfg={cfg} applyPatch={applyPatch} />

          {/* ── Phase 3C: Wake-event evaluator(背景噪音過濾)── */}
          <Section
            title="Wake-event 過濾(Evaluator,Phase 3C)"
            hint="Hey Mori 觸發後,STT 出來的 transcript 先過一輪 fast LLM 判斷:user 是不是真的在跟 Mori 講話?是 → 走正常 agent。否(自言自語 / 跟別人講話 / 念稿提到「Mori」)→ skip,不浪費 agent 跑無關內容。每次 wake 多 1 個 LLM call(~200ms,Groq 免費)。預設 OFF。"
          >
            <FormRow label="enabled" hint="OFF → 既有行為(直接進 agent)。ON → 多一層意圖判斷,過濾 wake-word false positive。建議 threshold 設低(0.35-0.5)但 evaluator ON,捕捉率 + 訊號比都高。">
              <input
                type="checkbox"
                checked={Boolean(cfg.evaluator?.enabled)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const ev = ensureSubObj(c, "evaluator");
                    ev.enabled = e.target.checked;
                  })
                }
              />
            </FormRow>
            <FormRow label="provider" hint="跑 evaluator 用的 LLM provider。預設 groq(快、便宜、免費 quota 大)。模型走該 provider 的 model 設定(`providers.groq.model`)。Gemini API key 有的話也行,但 quota 更精貴不推薦。">
              <Select
                value={cfg.evaluator?.provider ?? "groq"}
                onChange={(v) =>
                  applyPatch((c) => {
                    const ev = ensureSubObj(c, "evaluator");
                    ev.provider = v;
                  })
                }
                options={[
                  { value: "groq", label: "groq(預設,gpt-oss-120b 快又便宜)" },
                  { value: "gemini", label: "gemini API(會吃 Gemini quota)" },
                  { value: "ollama", label: "ollama(本地,需自架)" },
                ]}
              />
            </FormRow>
            <FormRow label="confidence_threshold" hint="LLM 判 background_noise 但 confidence 低於這值 → 不擋(避免 LLM 不確定時誤殺 user 真指令)。預設 0.85。設高 → 寬鬆,只擋 LLM 很確定的雜訊;設低 → 嚴格,LLM 略有懷疑就擋。0.5-0.95 都合理。">
              <input
                type="number"
                min={0.0}
                max={1.0}
                step={0.05}
                value={Number(cfg.evaluator?.confidence_threshold ?? 0.85)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const ev = ensureSubObj(c, "evaluator");
                    const n = Number(e.target.value);
                    ev.confidence_threshold = Number.isFinite(n) ? Math.max(0, Math.min(1, n)) : 0.85;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="ask_back_enabled"
              hint="LLM 判 unclear(半截話 / 模糊起頭)時,讓 Mori 用 TTS 反問(例「然後呢?」)而不是強跑 agent。預設 ON — 啟用 evaluator 通常就想要這個分流。OFF → unclear 當 address_mori 走 agent(舊行為)。即使 TTS 沒開,反問句也會在 ChatPanel 顯示。"
            >
              <input
                type="checkbox"
                checked={cfg.evaluator?.ask_back_enabled !== false}
                onChange={(e) =>
                  applyPatch((c) => {
                    const ev = ensureSubObj(c, "evaluator");
                    ev.ask_back_enabled = e.target.checked;
                  })
                }
              />
            </FormRow>
          </Section>

          {/* ── Phase 3D: Mori 講話(edge-tts speak-back)── */}
          <Section
            title="Mori 講話(TTS,Phase 3D)"
            hint="Agent 回應完成後,讓 Mori 用聲音念出來。預設 OFF。用 Microsoft Edge 免費 TTS(無 quota、native zh-TW)。需先在 Deps 頁裝「Mori 講話 runtime(edge-tts)」。"
          >
            <FormRow label="enabled" hint="OFF → Mori 只在 ChatPanel 顯示文字(目前行為)。ON → 同時用聲音念。長回應 TTS 會講久,可能 5-15 秒,中途無法打斷(後續版本加 stop 鈕)。">
              <input
                type="checkbox"
                checked={Boolean(cfg.tts?.enabled)}
                onChange={(e) =>
                  applyPatch((c) => {
                    const t = ensureSubObj(c, "tts");
                    t.enabled = e.target.checked;
                  })
                }
              />
            </FormRow>
            <FormRow label="voice" hint="Microsoft Edge TTS 的 zh-TW voice。HsiaoChen 偏年輕清亮(預設,配 Mori 精靈少女形象),HsiaoYu 較成熟標準。換其他語言請查 `edge-tts --list-voices`。">
              <Select
                value={cfg.tts?.voice ?? "zh-TW-HsiaoChenNeural"}
                onChange={(v) =>
                  applyPatch((c) => {
                    const t = ensureSubObj(c, "tts");
                    t.voice = v;
                  })
                }
                options={[
                  // zh-TW(台灣腔)
                  { value: "zh-TW-HsiaoChenNeural", label: "🇹🇼 zh-TW-HsiaoChenNeural(女,年輕清亮,預設)" },
                  { value: "zh-TW-HsiaoYuNeural", label: "🇹🇼 zh-TW-HsiaoYuNeural(女,較成熟標準)" },
                  { value: "zh-TW-YunJheNeural", label: "🇹🇼 zh-TW-YunJheNeural(男)" },
                  // zh-CN(大陸腔)— Xiaoyi Lively 元氣感對 Mori 形象很合
                  { value: "zh-CN-XiaoyiNeural", label: "🇨🇳 zh-CN-XiaoyiNeural(女,活潑元氣)" },
                  { value: "zh-CN-XiaoxiaoNeural", label: "🇨🇳 zh-CN-XiaoxiaoNeural(女,溫暖)" },
                  { value: "zh-CN-liaoning-XiaobeiNeural", label: "🇨🇳 zh-CN-liaoning-XiaobeiNeural(女,東北腔幽默)" },
                  { value: "zh-CN-shaanxi-XiaoniNeural", label: "🇨🇳 zh-CN-shaanxi-XiaoniNeural(女,陝西腔明亮)" },
                  // zh-HK(粵語)
                  { value: "zh-HK-HiuGaaiNeural", label: "🇭🇰 zh-HK-HiuGaaiNeural(女,粵語)" },
                  { value: "zh-HK-HiuMaanNeural", label: "🇭🇰 zh-HK-HiuMaanNeural(女,粵語)" },
                  // 其他語言
                  { value: "ja-JP-NanamiNeural", label: "🇯🇵 ja-JP-NanamiNeural(日文女)" },
                  { value: "en-US-JennyNeural", label: "🇺🇸 en-US-JennyNeural(英文女)" },
                  { value: "en-US-AriaNeural", label: "🇺🇸 en-US-AriaNeural(英文女,活潑)" },
                ]}
              />
            </FormRow>
            <FormRow label="" hint="試聽當前 voice。會 spawn Python edge-tts 子進程,有點延遲(2-5 秒)是正常。">
              <button
                className="mori-btn"
                onClick={async () => {
                  try {
                    await invoke("tts_preview", {
                      text: "嗨,我是 Mori。試聽聲音這樣 OK 嗎?",
                      voice: cfg.tts?.voice ?? null,
                    });
                  } catch (e) {
                    alert(`試聽失敗:${String(e)}`);
                  }
                }}
              >
                ▶ 試聽
              </button>
            </FormRow>
          </Section>
          </>}

          {/* ── Appearance ─────────────────────────────── */}
          {subTab === "appearance" && <>
          <Section
            title={t("config_tab.sections.appearance_locale")}
            hint={t("config_tab.sections.appearance_locale_hint")}
          >
            <FormRow label="locale" hint={t("config_tab.rows.hint_locale")}>
              <Select
                value={getStr(cfg, "locale", "zh-TW")}
                onChange={(v) => {
                  applyPatch((c) => setStrOrUndef(c, "locale", v));
                  // 立即切 i18next(不用等 save 才看到)
                  setLocale(v as "zh-TW" | "en").catch(() => {});
                }}
                options={[
                  { value: "zh-TW", label: "繁體中文 (zh-TW)" },
                  { value: "en", label: "English (en)" },
                ]}
              />
            </FormRow>
          </Section>
          <ThemeSection />
          <Section
            title={t("config_tab.sections.appearance_floating")}
            hint={t("config_tab.sections.appearance_floating_hint")}
          >
            <FormRow
              label={t("config_tab.rows.floating_show_mode")}
              hint={t("config_tab.rows.hint_floating_show_mode")}
            >
              <Select
                value={cfg.floating?.show_mode ?? "always"}
                options={[
                  { value: "always", label: t("config_tab.rows.floating_show_always") },
                  { value: "recording", label: t("config_tab.rows.floating_show_recording") },
                  { value: "off", label: t("config_tab.rows.floating_show_off") },
                ]}
                onChange={(v) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    f.show_mode = v;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="animated"
              hint={t("config_tab.rows.hint_floating_animated")}
            >
              <input
                type="checkbox"
                checked={cfg.floating?.animated ?? true}
                onChange={(e) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    f.animated = e.target.checked;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="wander"
              hint={t("config_tab.rows.hint_floating_wander")}
            >
              <input
                type="checkbox"
                checked={cfg.floating?.wander ?? false}
                onChange={(e) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    if (e.target.checked) f.wander = true;
                    else delete f.wander;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="backplate"
              hint={t("config_tab.rows.hint_backplate")}
            >
              <Select
                value={
                  (cfg.floating?.backplate as string | undefined) ??
                  (cfg.floating?.x11_backplate as string | undefined) ??
                  defaultBackplate
                }
                onChange={(v) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    f.backplate = v;
                    // 舊 key 仍可讀;一旦使用者存檔就收斂到跨平台 key。
                    delete f.x11_backplate;
                  })
                }
                options={[
                  { value: "logo", label: "跟隨角色包背板" },
                  { value: "plain", label: "不顯示背板" },
                ]}
              />
            </FormRow>
            <CharacterPicker />
          </Section>
          </>}

          {/* ── Hotkey ─────────────────────────────────── */}
          {subTab === "hotkey" && <>
          <Section
            title={t("config_tab.sections.hotkey_toggle_mode")}
            hint={t("config_tab.sections.hotkey_toggle_mode_hint")}
          >
            <FormRow
              label="toggle_mode"
              hint={t("config_tab.rows.hint_hotkey_toggle_mode")}
            >
              <Select
                value={getStr(cfg.hotkeys, "toggle_mode", "toggle")}
                onChange={(v) =>
                  applyPatch((c) => {
                    const h = ensureSubObj(c, "hotkeys");
                    if (v === "toggle") delete h.toggle_mode;
                    else h.toggle_mode = v;
                    if (Object.keys(h).length === 0) delete c.hotkeys;
                  })
                }
                options={[
                  { value: "toggle", label: "toggle(一按切換)" },
                  { value: "hold", label: "hold(按住錄、放開停)" },
                ]}
              />
            </FormRow>
            <p className="mori-config-section-hint" style={{ marginTop: "0.4em" }}>
              兩種模式共用同一個 chord(預設 <code>Ctrl+Alt+Space</code>),只是按下 / 放開的解讀不同。
              按 <strong>儲存</strong> 後 Mori 立即重讀,下一次按鍵就走新模式。
            </p>
          </Section>

          <Section
            title={t("config_tab.sections.hotkey_keys")}
            hint={
              sessionType === "wayland"
                ? "Wayland 上實際鍵位由系統設定決定 — 改 config.json 沒用,要去 GNOME Settings → Keyboard 改。"
                : sessionType === "x11"
                ? "X11 上 config.json 是 source of truth,點欄位後直接按想用的組合鍵,按儲存後重啟 Mori 生效。"
                : "Windows / macOS 同樣以這裡為準,點欄位後直接按想用的組合鍵,按儲存後重啟 Mori 生效。"
            }
          >
            <FormRow
              label="toggle"
              hint={t("config_tab.rows.hint_hotkey_recording")}
            >
              <HotkeyInput
                value={getStr(cfg.hotkeys, "toggle", "Ctrl+Alt+Space")}
                placeholder="Ctrl+Alt+Space"
                onChange={(chord) =>
                  applyPatch((c) => {
                    const h = ensureSubObj(c, "hotkeys");
                    setStrOrUndef(h, "toggle", chord);
                    if (Object.keys(h).length === 0) delete c.hotkeys;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="cancel"
              hint={t("config_tab.rows.hint_hotkey_cancel")}
            >
              <HotkeyInput
                value={getStr(cfg.hotkeys, "cancel", "Ctrl+Alt+Escape")}
                placeholder="Ctrl+Alt+Escape"
                onChange={(chord) =>
                  applyPatch((c) => {
                    const h = ensureSubObj(c, "hotkeys");
                    setStrOrUndef(h, "cancel", chord);
                    if (Object.keys(h).length === 0) delete c.hotkeys;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="paste last"
              hint={t("config_tab.rows.hint_hotkey_paste_last")}
            >
              <HotkeyInput
                value={getStr(cfg.hotkeys, "paste_last", "Ctrl+Alt+V")}
                placeholder="Ctrl+Alt+V"
                onChange={(chord) =>
                  applyPatch((c) => {
                    const h = ensureSubObj(c, "hotkeys");
                    setStrOrUndef(h, "paste_last", chord);
                    if (Object.keys(h).length === 0) delete c.hotkeys;
                  })
                }
              />
            </FormRow>
            <FormRow
              label="picker"
              hint={t("config_tab.rows.hint_hotkey_picker")}
            >
              <HotkeyInput
                value={getStr(cfg.hotkeys, "picker", "Ctrl+Alt+P")}
                placeholder="Ctrl+Alt+P"
                onChange={(chord) =>
                  applyPatch((c) => {
                    const h = ensureSubObj(c, "hotkeys");
                    setStrOrUndef(h, "picker", chord);
                    if (Object.keys(h).length === 0) delete c.hotkeys;
                  })
                }
              />
            </FormRow>
            {(() => {
              const chords = [
                ["toggle", getStr(cfg.hotkeys, "toggle", "Ctrl+Alt+Space")],
                ["cancel", getStr(cfg.hotkeys, "cancel", "Ctrl+Alt+Escape")],
                ["picker", getStr(cfg.hotkeys, "picker", "Ctrl+Alt+P")],
                ["paste_last", getStr(cfg.hotkeys, "paste_last", "Ctrl+Alt+V")],
              ] as const;
              const dup = chords.find(
                ([, a], i) => chords.some(([, b], j) => j > i && normalizeChord(a) === normalizeChord(b)),
              );
              return dup ? (
                <p className="mori-config-section-hint" style={{ color: "var(--c-warning-text)" }}>
                  有兩個熱鍵設成同一組({dup[1]}),只有一個會生效,請改掉其中一個。
                </p>
              ) : null;
            })()}
            {sessionType === "wayland" && (
              <p
                className="mori-config-section-hint"
                style={{ marginTop: "0.4em", borderLeft: "3px solid var(--mori-accent, #888)", paddingLeft: "0.6em" }}
              >
                Wayland portal 規範:第一次 Mori 啟動時 compositor(GNOME / KDE / …)會把預設 chord 記成「使用者要的綁定」,
                之後改 config.json <strong>不會自動覆寫</strong>。要改實際鍵位:
                <br />• GNOME 走 Settings → Keyboard → View and Customize Shortcuts
                <br />• 或刪掉 <code>~/.local/share/xdg-desktop-portal/permissions</code> 讓 Mori 下次啟動重新走權限 dialog
              </p>
            )}
          </Section>
          </>}

          {/* ── X11 only ────────────────────────────────── */}
          {subTab === "x11" && isX11 && <>
          <Section
            title={t("config_tab.sections.x11_floating")}
            hint={t("config_tab.sections.x11_floating_hint")}
          >
            <FormRow
              label="x11 shape"
              hint={t("config_tab.rows.hint_x11_shape")}
            >
              <Select
                value={cfg.floating?.x11_shape ?? "circle"}
                onChange={(v) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    f.x11_shape = v;
                  })
                }
                options={[
                  { value: "square", label: "正方(無圓角)" },
                  { value: "rounded", label: "圓角矩形" },
                  { value: "circle", label: "圓形(玻璃球)" },
                ]}
              />
            </FormRow>
            <FormRow
              label="x11 shape radius"
              hint={t("config_tab.rows.hint_x11_radius")}
            >
              <input
                type="number"
                min={1}
                max={80}
                value={cfg.floating?.x11_shape_radius ?? 16}
                onChange={(e) =>
                  applyPatch((c) => {
                    const f = ensureSubObj(c, "floating");
                    f.x11_shape_radius = Number(e.target.value) || 16;
                  })
                }
                style={{ width: 70 }}
              />
            </FormRow>
          </Section>
          </>}

          {/* ── Annuli(vault-backed reflection engine) ────── */}
          {subTab === "annuli" && <>
          <AnnuliStatusBanner />
          <Section
            title={t("config_tab.sections.annuli_connection")}
            hint={t("config_tab.sections.annuli_connection_hint")}
          >
            <FormRow label="enabled" hint={t("config_tab.rows.hint_annuli_enabled")}>
              <input
                type="checkbox"
                checked={cfg.annuli?.enabled ?? false}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    a.enabled = e.target.checked;
                  })
                }
              />
            </FormRow>
            <FormRow label="endpoint" hint={t("config_tab.rows.hint_annuli_endpoint")}>
              <input
                type="text"
                className="mori-input"
                placeholder="http://localhost:5000"
                value={cfg.annuli?.endpoint ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    setStrOrUndef(a, "endpoint", e.target.value);
                  })
                }
              />
            </FormRow>
            <FormRow label="spirit_name" hint={t("config_tab.rows.hint_annuli_spirit")}>
              <input
                type="text"
                className="mori-input"
                placeholder="mori"
                value={cfg.annuli?.spirit_name ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    setStrOrUndef(a, "spirit_name", e.target.value);
                  })
                }
              />
            </FormRow>
            <FormRow label="user_id" hint={t("config_tab.rows.hint_annuli_user_id")}>
              <input
                type="text"
                className="mori-input"
                placeholder="yazelin"
                value={cfg.annuli?.user_id ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    setStrOrUndef(a, "user_id", e.target.value);
                  })
                }
              />
            </FormRow>
            <FormRow label="soul_token" hint={t("config_tab.rows.hint_annuli_soul_token")}>
              <input
                type="password"
                className="mori-input"
                placeholder={t("config_tab.rows.field_empty_readonly")}
                value={cfg.annuli?.soul_token ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    setStrOrUndef(a, "soul_token", e.target.value);
                  })
                }
              />
            </FormRow>
            <FormRow label="timeout_secs" hint={t("config_tab.rows.hint_annuli_timeout")}>
              <input
                type="number"
                className="mori-input"
                min={1}
                max={600}
                placeholder="10"
                value={cfg.annuli?.timeout_secs ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    const n = parseInt(e.target.value, 10);
                    if (isNaN(n)) {
                      delete a.timeout_secs;
                    } else {
                      a.timeout_secs = n;
                    }
                  })
                }
              />
            </FormRow>
          </Section>
          <Section
            title={t("config_tab.sections.annuli_basic_auth")}
            hint={t("config_tab.sections.annuli_basic_auth_hint")}
          >
            <FormRow label="user">
              <input
                type="text"
                className="mori-input"
                placeholder={t("config_tab.rows.field_empty_no_basic_auth")}
                value={cfg.annuli?.basic_auth?.user ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    const v = e.target.value;
                    if (!v && !(a.basic_auth?.pass)) {
                      delete a.basic_auth;
                      return;
                    }
                    const ba = ensureSubObj(a, "basic_auth");
                    setStrOrUndef(ba, "user", v);
                  })
                }
              />
            </FormRow>
            <FormRow label="pass">
              <input
                type="password"
                className="mori-input"
                value={cfg.annuli?.basic_auth?.pass ?? ""}
                onChange={(e) =>
                  applyPatch((c) => {
                    const a = ensureSubObj(c, "annuli");
                    const v = e.target.value;
                    if (!v && !(a.basic_auth?.user)) {
                      delete a.basic_auth;
                      return;
                    }
                    const ba = ensureSubObj(a, "basic_auth");
                    setStrOrUndef(ba, "pass", v);
                  })
                }
              />
            </FormRow>
          </Section>
          </>}

          {/* ── Corrections.md(獨立檔,獨立 save) ────────── */}
          {subTab === "corrections" && <>
          <Section
            title="校正(LLM audit)"
            hint="Mori 對話結束後跑一次 LLM(預設 Groq gpt-oss-120b 便宜),把可能的 STT 諧音錯字候選放進「校正盒」分頁,等你確認加入字典。關掉就不跑。"
          >
            <FormRow label="enabled" hint="ON → 對話結束後自動偵測諧音錯字,結果放進校正盒等確認。OFF → 不跑 LLM,不產生候選。">
              <input
                type="checkbox"
                checked={auditCfg.enabled}
                onChange={(e) => saveAudit({ ...auditCfg, enabled: e.target.checked })}
              />
            </FormRow>
          </Section>
          <Section
            title="字典硬轉"
            hint="LLM cleanup 完之後,程式直接套 corrections.md 字典條目進 cleaned 文字(strict string replace)。100% reliable 但 context-free(類似 OpenCC 簡繁硬轉)。關掉的話完全靠 LLM cleanup,漏率高但有上下文判斷。"
          >
            <FormRow label="enabled" hint="ON(預設):字典條目 100% 套用,context-free。OFF:不硬轉,完全靠 LLM cleanup(漏率高但 context-aware)。">
              <input
                type="checkbox"
                checked={substituteCfg.enabled}
                onChange={(e) => saveSubstitute({ enabled: e.target.checked })}
              />
            </FormRow>
          </Section>
          <Section
            title={t("config_tab.sections.corrections_title")}
            hint={t("config_tab.sections.corrections_hint")}
          >
            <textarea
              className="mori-config-textarea"
              spellCheck={false}
              value={corrText}
              onChange={(e) => setCorrText(e.target.value)}
              rows={20}
            />
            <div className="mori-config-actions">
              <button
                className="mori-btn primary"
                onClick={saveCorrections}
                disabled={!corrDirty}
                title={t("config_tab.rows.save_corrections_only_hint")}
              >{t("config_tab.rows.save_corrections")}</button>
              <button
                className="mori-btn"
                onClick={() => setCorrText(corrOrig)}
                disabled={!corrDirty}
              >{t("common.revert")}</button>
              <StatusBadge status={corrStatus} />
            </div>
          </Section>
          </>}

          {/* ── 通知(popup / OS notification)── 2026-05-22 Task 11 ── */}
          {subTab === "notifications" && <>
          <Section
            title="通知"
            hint="Reminder 到期時要如何告訴你。In-app popup 是主路徑(最可靠);OS 桌面通知為輔。"
          >
            <FormRow label="In-app popup" hint="Reminder fire 時在 Mori 視窗內彈出 popup 視窗。建議保持開啟作為主通知路徑。">
              <input
                type="checkbox"
                checked={notifCfg.popup_enabled}
                onChange={(e) => saveNotif({ ...notifCfg, popup_enabled: e.target.checked })}
              />
            </FormRow>
            <FormRow
              label="OS 桌面通知"
              hint="透過作業系統通知中心顯示通知。⚠ 在 Linux GNOME 上若 Mori 有 alwaysOnTop 視窗可能被 shell 抑制。建議 in-app popup 保持開啟為主路徑。"
            >
              <input
                type="checkbox"
                checked={notifCfg.os_notification_enabled}
                onChange={(e) => saveNotif({ ...notifCfg, os_notification_enabled: e.target.checked })}
              />
            </FormRow>
            {!notifCfg.popup_enabled && !notifCfg.os_notification_enabled && (
              <p className="mori-config-section-hint" style={{ marginTop: "0.4em", borderLeft: "3px solid var(--mori-danger, #c66)", paddingLeft: "0.6em", color: "var(--mori-danger, #c66)" }}>
                ⚠ 你關掉了所有通知方式 — reminder fire 後不會主動告訴你。
              </p>
            )}
          </Section>
          </>}

          {/* ── Raw JSON view ──────────────────────────── */}
          {subTab === "raw" && <>
          <Section
            title={t("config_tab.sections.raw_title")}
            hint={t("config_tab.sections.raw_hint")}
          >
            <textarea
              className={`mori-config-textarea ${rawError ? "has-error" : ""}`}
              spellCheck={false}
              value={raw}
              onChange={(e) => setRaw(e.target.value)}
              rows={28}
            />
            {rawError && (
              <div className="mori-config-error">JSON parse error: {rawError}</div>
            )}
          </Section>
          </>}
        </div>
      </div>
    </div>
  );
}

// ─── Wake-word model picker(Phase 3A.2)─────────────────────────────
//
// 列 ~/.mori/wakeword/*.onnx 給 user 選,套用後若在 Listening mode 自動 restart
// listener。訓練本身 30-50 分鐘 + 需 ~10GB datasets,不適合 UI inline —
// 給「複製 CLI 指令到 terminal 跑」按鈕 + 訓完按 refresh 重抓 model list。

type WakeModelInfo = {
  path: string;
  slug: string;
  size_bytes: number;
  modified_secs: number;
  is_active: boolean;
};

function formatModelSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function WakeWordModelPicker() {
  const [models, setModels] = useState<WakeModelInfo[]>([]);
  const [loading, setLoading] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const [trainPhrase, setTrainPhrase] = useState("");
  const [trainCmd, setTrainCmd] = useState("");
  const [showTrainHelper, setShowTrainHelper] = useState(false);

  const refresh = async () => {
    setLoading(true);
    try {
      const list = await invoke<WakeModelInfo[]>("wake_word_list_models");
      setModels(list);
    } catch (e) {
      console.error("wake_word_list_models", e);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    refresh();
  }, []);

  const flash = (m: string) => {
    setMsg(m);
    setTimeout(() => setMsg(null), 3000);
  };

  const applyModel = async (path: string) => {
    try {
      await invoke("wake_word_set_model", { path });
      const restarted = await invoke<boolean>("wake_word_restart_listener");
      flash(
        restarted
          ? "✓ 已套用 + 重啟 listener(Listening mode)"
          : "✓ 已套用(下次進 Listening mode 生效)",
      );
      await refresh();
    } catch (e) {
      flash(`套用失敗:${String(e)}`);
    }
  };

  const genTrainCmd = async () => {
    setTrainCmd("");
    try {
      const cmd = await invoke<string>("wake_word_train_command", { phrase: trainPhrase });
      setTrainCmd(cmd);
    } catch (e) {
      flash(String(e));
    }
  };

  const copyCmd = async () => {
    try {
      await navigator.clipboard.writeText(trainCmd);
      flash("✓ 已複製到剪貼簿,貼到 terminal 跑");
    } catch (e) {
      flash(`copy failed: ${String(e)}`);
    }
  };

  return (
    <FormRow
      label="custom model"
      hint="切換 wake-word 模型(`~/.mori/wakeword/*.onnx`)。bundled hey-mori.onnx 是 TTS-only 通用版,訓練自己的 phrase / 對自己聲線 fine-tune 命中率高很多。訓練流程見 examples/scripts/README.wake-train.md(30-50 分鐘 + ~10GB datasets,Linux only)。"
    >
      <div style={{ display: "flex", flexDirection: "column", gap: 6, width: "100%" }}>
        <div style={{ display: "flex", gap: 6, alignItems: "center", flexWrap: "wrap" }}>
          {loading ? (
            <span style={{ fontSize: 12, color: "var(--c-text-muted)" }}>讀取中...</span>
          ) : models.length === 0 ? (
            <span style={{ fontSize: 12, color: "var(--c-text-muted)" }}>
              ~/.mori/wakeword/ 沒任何 .onnx — 開機應該會放 bundled 進去,確認跑過 Mori 一次
            </span>
          ) : (
            models.map((m) => (
              <button
                key={m.path}
                onClick={() => !m.is_active && applyModel(m.path)}
                disabled={m.is_active}
                title={`${m.path}\n${formatModelSize(m.size_bytes)} · modified ${new Date(m.modified_secs * 1000).toLocaleString()}`}
                style={{
                  padding: "4px 10px",
                  borderRadius: 6,
                  fontSize: 12,
                  cursor: m.is_active ? "default" : "pointer",
                  background: m.is_active ? "var(--c-active-bg)" : "var(--c-input-bg)",
                  border: m.is_active
                    ? "1px solid var(--c-active-border)"
                    : "1px solid var(--c-border)",
                  color: m.is_active ? "var(--c-icon-active)" : "var(--c-text)",
                }}
              >
                {m.is_active && "● "}
                {m.slug}
                <span style={{ marginLeft: 6, fontSize: 10, color: "var(--c-text-muted)" }}>
                  {formatModelSize(m.size_bytes)}
                </span>
              </button>
            ))
          )}
          <button
            className="mori-btn small ghost"
            onClick={refresh}
            style={{ fontSize: 11, marginLeft: 6 }}
          >
            ↻
          </button>
          <button
            className="mori-btn small ghost"
            onClick={() => setShowTrainHelper((v) => !v)}
            style={{ fontSize: 11 }}
          >
            {showTrainHelper ? "收起訓練" : "訓練新 phrase"}
          </button>
        </div>
        {msg && (
          <span style={{ fontSize: 11, color: "var(--c-text-muted)" }}>{msg}</span>
        )}
        {showTrainHelper && (
          <div
            style={{
              marginTop: 4,
              padding: 10,
              background: "var(--c-input-bg)",
              border: "1px solid var(--c-border)",
              borderRadius: 6,
              fontSize: 12,
              color: "var(--c-text)",
            }}
          >
            <p style={{ margin: "0 0 6px", color: "var(--c-text-muted)" }}>
              訓練在 terminal 跑(30-50 分鐘,Linux only)。
              先依照 <code>examples/scripts/README.wake-train.md</code> 做一次性 setup,
              然後輸入 phrase 產生指令貼到 terminal 跑。完成後按 ↻ refresh 抓新 model。
            </p>
            <div style={{ display: "flex", gap: 6 }}>
              <input
                type="text"
                placeholder='例:"Hey Mori" / "嘿 小森"'
                value={trainPhrase}
                onChange={(e) => setTrainPhrase(e.target.value)}
                style={{
                  flex: 1,
                  padding: "4px 8px",
                  fontSize: 12,
                  background: "var(--c-surface-bg)",
                  color: "var(--c-text)",
                  border: "1px solid var(--c-border)",
                  borderRadius: 4,
                }}
              />
              <button
                className="mori-btn small ghost"
                onClick={genTrainCmd}
                disabled={!trainPhrase.trim()}
              >
                產生指令
              </button>
            </div>
            {trainCmd && (
              <div
                style={{
                  marginTop: 8,
                  padding: 8,
                  background: "var(--c-surface-bg)",
                  border: "1px solid var(--c-border)",
                  borderRadius: 4,
                  fontFamily: "ui-monospace, monospace",
                  fontSize: 11,
                  color: "var(--c-mono-color)",
                  display: "flex",
                  alignItems: "center",
                  gap: 6,
                }}
              >
                <code style={{ flex: 1, whiteSpace: "pre-wrap", wordBreak: "break-all" }}>
                  {trainCmd}
                </code>
                <button
                  className="mori-btn small ghost"
                  onClick={copyCmd}
                  style={{ fontSize: 11, flexShrink: 0 }}
                >
                  複製
                </button>
              </div>
            )}
          </div>
        )}
      </div>
    </FormRow>
  );
}

// ─── Annuli status banner(Config tab Annuli 段頭) ───────────────────
//
// 顯示當前 annuli 連線狀態 — endpoint / configured / reachable / soul_token /
// supervisor 是否在跑。Save 後 annuli_reload 跑完,點重新檢查或自動 30s 一次。

type AnnuliStatusBannerStatus = {
  configured: boolean;
  reachable: boolean;
  endpoint: string | null;
  spirit: string | null;
  user_id: string | null;
  soul_token_configured: boolean;
  error: string | null;
};

function AnnuliStatusBanner() {
  const [status, setStatus] = useState<AnnuliStatusBannerStatus | null>(null);
  const [checking, setChecking] = useState(false);

  const refresh = async () => {
    setChecking(true);
    try {
      const st = await invoke<AnnuliStatusBannerStatus>("annuli_status");
      setStatus(st);
    } catch (e) {
      console.error("[annuli status banner]", e);
      setStatus(null);
    } finally {
      setChecking(false);
    }
  };

  useEffect(() => {
    refresh();
    const id = setInterval(refresh, 30_000);
    return () => clearInterval(id);
  }, []);

  // 三色狀態(對齊 --c-*-bg/text token,light/dark 都 OK):
  // - 綠 connected: configured + reachable
  // - 黃 unreachable: configured + !reachable(annuli 沒跑)
  // - 灰 disabled: !configured(fallback LocalMarkdown)
  let bg = "var(--c-input-bg)";
  let border = "var(--c-border)";
  let label = "(載入中…)";
  let detail: React.ReactNode = null;
  if (status) {
    if (!status.configured) {
      bg = "var(--c-input-bg)";
      border = "var(--c-border)";
      label = "● Disabled — 走本機 ~/.mori/memory/ fallback";
      detail = (
        <span style={{ color: "var(--c-text-muted)" }}>
          打開下方 enabled + 填 endpoint/spirit/user_id,儲存後自動熱重載 client。
        </span>
      );
    } else if (status.reachable) {
      bg = "var(--c-success-bg)";
      border = "var(--c-border-strong)";
      label = "● Connected";
      detail = (
        <span style={{ color: "var(--c-text)" }}>
          {status.endpoint} · spirit=<code>{status.spirit ?? "?"}</code> · user_id=
          <code>{status.user_id ?? "?"}</code> · soul_token{" "}
          {status.soul_token_configured ? "✓ 已設" : "✗ 未設(寫敏感資料會 403)"}
        </span>
      );
    } else {
      bg = "var(--c-warning-bg)";
      border = "var(--c-warning-border)";
      label = "● Unreachable — annuli 沒在跑 / endpoint 不對";
      detail = (
        <span style={{ color: "var(--c-warning-text)" }}>
          {status.endpoint ?? "(無 endpoint)"} {status.error ? `· ${status.error}` : ""}
          {" — Annuli tab 一鍵啟用,或 "}
          <code>cd ~/mori-universe/annuli && python main.py admin --port 5000</code>
        </span>
      );
    }
  }

  return (
    <div
      style={{
        display: "flex",
        flexDirection: "column",
        gap: 4,
        padding: "10px 14px",
        marginBottom: 12,
        background: bg,
        border: `1px solid ${border}`,
        borderRadius: 6,
        fontSize: 12.5,
      }}
    >
      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
        <strong style={{ color: "var(--c-text-strong)" }}>{label}</strong>
        <button
          className="mori-btn small ghost"
          onClick={refresh}
          disabled={checking}
          style={{ fontSize: 11 }}
        >
          {checking ? "檢查中…" : "↻ 重新檢查"}
        </button>
      </div>
      {detail && <div>{detail}</div>}
    </div>
  );
}

// ─── Provider card ──────────────────────────────────────────────────

type ProviderField = {
  key: string;
  label: string;
  hint?: string;
  secret?: boolean;
};

function ProviderCard({
  name,
  cfg,
  fields,
  hint,
  onPatch,
}: {
  name: string;
  cfg: AnyObj | undefined;
  fields: ProviderField[];
  hint?: string;
  onPatch: (patch: (provider: AnyObj) => void) => void;
}) {
  const [collapsed, setCollapsed] = useState(true);
  const present = !!cfg && Object.keys(cfg).length > 0;
  return (
    <div className={`mori-provider-card ${collapsed ? "collapsed" : ""}`}>
      <div
        className="mori-provider-card-head"
        onClick={() => setCollapsed(!collapsed)}
      >
        <span className="mori-provider-name">{name}</span>
        {present && <span className="mori-provider-set">已設</span>}
        {hint && <span className="mori-provider-hint">{hint}</span>}
        <span className="mori-provider-toggle">{collapsed ? "▸" : "▾"}</span>
      </div>
      {!collapsed && (
        <div className="mori-provider-card-body">
          {fields.map((f) => (
            <FormRow key={f.key} label={f.label} hint={f.hint}>
              <input
                className="mori-input"
                type={f.secret ? "password" : "text"}
                autoComplete="off"
                value={cfg?.[f.key] == null ? "" : String(cfg[f.key])}
                onChange={(e) =>
                  onPatch((p) => {
                    if (e.target.value === "") delete p[f.key];
                    else p[f.key] = e.target.value;
                  })
                }
              />
            </FormRow>
          ))}
        </div>
      )}
    </div>
  );
}

// 自訂 / 未列在 PROVIDER_SCHEMAS 的 provider — 用通用 KvTable 編輯任意 key/value,
// 適合 OpenAI-compat 自訂端點(`api_base` / `api_key_env` / `model` ...)。
function CustomProviderCard({
  name,
  cfg,
  onPatch,
  onDelete,
}: {
  name: string;
  cfg: AnyObj | undefined;
  onPatch: (patch: (provider: AnyObj) => void) => void;
  onDelete: () => void;
}) {
  const [collapsed, setCollapsed] = useState(true);
  const present = !!cfg && Object.keys(cfg).length > 0;
  const rows: Array<{ k: string; v: string }> = cfg
    ? Object.entries(cfg).map(([k, v]) => ({ k, v: v == null ? "" : String(v) }))
    : [];
  return (
    <div className={`mori-provider-card ${collapsed ? "collapsed" : ""}`}>
      <div
        className="mori-provider-card-head"
        onClick={() => setCollapsed(!collapsed)}
      >
        <span className="mori-provider-name">{name}</span>
        <span className="mori-provider-hint" style={{ opacity: 0.6 }}>自訂</span>
        {present && <span className="mori-provider-set">已設</span>}
        <span className="mori-provider-toggle">{collapsed ? "▸" : "▾"}</span>
      </div>
      {!collapsed && (
        <div className="mori-provider-card-body">
          <KvTable
            rows={rows}
            setRows={(newRows) => {
              onPatch((p) => {
                // 整個重寫:把舊 key 全清掉再放新的(否則刪除的 row 留在 JSON)。
                for (const k of Object.keys(p)) delete p[k];
                for (const { k, v } of newRows) {
                  if (k) p[k] = v;
                }
              });
            }}
            keyPlaceholder="api_base / api_key_env / model ..."
            valuePlaceholder=""
          />
          <button
            className="mori-btn small ghost"
            style={{ marginTop: 8 }}
            onClick={(e) => {
              e.stopPropagation();
              if (confirm(`刪除 provider "${name}"?\n(只清除 config.json 中此 provider 的條目)`)) {
                onDelete();
              }
            }}
          >
            刪除此 provider
          </button>
        </div>
      )}
    </div>
  );
}

// 「+ 新增 provider」按鈕 — 點開後輸入名稱, 按 Enter 加入(空 object), 接著可用
// CustomProviderCard 編輯其欄位。
function AddProviderButton({
  existingNames,
  onAdd,
}: {
  existingNames: string[];
  onAdd: (name: string) => void;
}) {
  const [editing, setEditing] = useState(false);
  const [name, setName] = useState("");
  const trimmed = name.trim();
  const dup = trimmed && existingNames.includes(trimmed);
  if (!editing) {
    return (
      <button
        className="mori-btn small"
        style={{ marginTop: 8 }}
        onClick={() => {
          setEditing(true);
          setName("");
        }}
      >
        + 新增 provider
      </button>
    );
  }
  return (
    <div style={{ display: "flex", gap: 8, marginTop: 8, alignItems: "center" }}>
      <input
        className="mori-input"
        autoFocus
        placeholder="provider 名稱 (e.g. azure-gpt41)"
        value={name}
        onChange={(e) => setName(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && trimmed && !dup) {
            onAdd(trimmed);
            setEditing(false);
          } else if (e.key === "Escape") {
            setEditing(false);
          }
        }}
      />
      <button
        className="mori-btn small"
        disabled={!trimmed || !!dup}
        onClick={() => {
          onAdd(trimmed);
          setEditing(false);
        }}
      >
        加入
      </button>
      <button className="mori-btn small ghost" onClick={() => setEditing(false)}>
        取消
      </button>
      {dup && <span style={{ color: "var(--danger, #c00)", fontSize: 12 }}>已存在</span>}
    </div>
  );
}

export default ConfigTab;
