// 長期記憶的連線狀態（後端 `memory_status` command 與 `memory-status-changed` 事件的格式）。

export type MemoryLinkStatus = {
  /** "remote"（線上）或 "local"（走本機） */
  backend: string;
  /** 設了遠端但現在連不上 */
  offline: boolean;
  /** 離線原因代碼：unreachable / unauthorized / forbidden / busy；線上時是 null */
  reason: string | null;
};

/** 頂列要不要顯示「長期記憶離線」。 */
export function showMemoryOfflineBadge(status: MemoryLinkStatus | null): boolean {
  return !!status && status.offline;
}

/** 狀態視窗「長期記憶」那一列要用的語系鍵。 */
export function memoryStatusLabelKey(status: MemoryLinkStatus | null): string {
  if (!status) return "chat_panel.memory_status_unknown";
  if (status.offline) {
    switch (status.reason) {
      case "unauthorized":
        return "chat_panel.memory_status_offline_unauthorized";
      case "forbidden":
        return "chat_panel.memory_status_offline_forbidden";
      case "busy":
        return "chat_panel.memory_status_offline_busy";
      default:
        return "chat_panel.memory_status_offline_unreachable";
    }
  }
  return status.backend === "remote"
    ? "chat_panel.memory_status_remote"
    : "chat_panel.memory_status_local";
}
