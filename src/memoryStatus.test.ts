import { describe, expect, it } from "vitest";
import { memoryStatusLabelKey, showMemoryOfflineBadge } from "./memoryStatus";
import zhTW from "./i18n/locales/zh-TW.json";
import en from "./i18n/locales/en.json";

const lookup = (dict: unknown, key: string): unknown =>
  key.split(".").reduce<unknown>((o, k) => (o as Record<string, unknown> | undefined)?.[k], dict);

describe("長期記憶狀態顯示", () => {
  it("只有離線時顯示徽章", () => {
    expect(showMemoryOfflineBadge(null)).toBe(false);
    expect(showMemoryOfflineBadge({ backend: "remote", offline: false, reason: null })).toBe(false);
    expect(showMemoryOfflineBadge({ backend: "local", offline: false, reason: null })).toBe(false);
    expect(showMemoryOfflineBadge({ backend: "local", offline: true, reason: "unreachable" })).toBe(true);
  });

  it("狀態對到語系鍵", () => {
    expect(memoryStatusLabelKey(null)).toBe("chat_panel.memory_status_unknown");
    expect(memoryStatusLabelKey({ backend: "remote", offline: false, reason: null })).toBe(
      "chat_panel.memory_status_remote",
    );
    expect(memoryStatusLabelKey({ backend: "local", offline: false, reason: null })).toBe(
      "chat_panel.memory_status_local",
    );
    expect(memoryStatusLabelKey({ backend: "local", offline: true, reason: "unauthorized" })).toBe(
      "chat_panel.memory_status_offline_unauthorized",
    );
    expect(memoryStatusLabelKey({ backend: "local", offline: true, reason: "forbidden" })).toBe(
      "chat_panel.memory_status_offline_forbidden",
    );
    expect(memoryStatusLabelKey({ backend: "local", offline: true, reason: "busy" })).toBe(
      "chat_panel.memory_status_offline_busy",
    );
    expect(memoryStatusLabelKey({ backend: "local", offline: true, reason: "其他" })).toBe(
      "chat_panel.memory_status_offline_unreachable",
    );
  });

  it("兩個語系都有這些字串", () => {
    const keys = [
      "chat_panel.memory_offline_badge",
      "chat_panel.memory_offline_badge_title",
      "chat_panel.memory_status_label",
      "chat_panel.memory_status_unknown",
      "chat_panel.memory_status_remote",
      "chat_panel.memory_status_local",
      "chat_panel.memory_status_offline_unreachable",
      "chat_panel.memory_status_offline_unauthorized",
      "chat_panel.memory_status_offline_busy",
      "chat_panel.memory_status_offline_forbidden",
      "annuli_tab.archived_badge",
      "annuli_tab.archived_badge_title",
    ];
    for (const k of keys) {
      expect(typeof lookup(zhTW, k), `zh-TW 缺 ${k}`).toBe("string");
      expect(typeof lookup(en, k), `en 缺 ${k}`).toBe("string");
    }
    expect(lookup(zhTW, "chat_panel.memory_offline_badge")).toBe("長期記憶離線");
    expect(lookup(zhTW, "annuli_tab.archived_badge")).toBe("已封存");
  });
});
