// corrections.md 儲存前檢查。解析規則對齊 crates/mori-core/src/corrections_apply.rs。

/** 回傳問題描述;沒問題回空陣列。完全相同的重複行無害,不報。 */
export function correctionProblems(content: string): string[] {
  const targets = new Map<string, string>();
  const problems: string[] = [];
  for (const line of content.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed.startsWith("- ")) continue;
    const arrow = trimmed.lastIndexOf(" -> ");
    if (arrow < 0) continue;
    const wrongs = trimmed.slice(2, arrow).trim();
    const suggested = trimmed.slice(arrow + 4).trim();
    if (!suggested) continue;
    const isRegex = wrongs.length > 2 && wrongs.startsWith("/") && wrongs.endsWith("/");
    for (const raw of isRegex ? [wrongs] : wrongs.split(",")) {
      const wrong = raw.trim();
      if (!wrong || wrong === suggested) continue;
      const previous = targets.get(wrong);
      if (previous !== undefined && previous !== suggested) {
        problems.push(`「${wrong}」同時對到「${previous}」和「${suggested}」`);
      }
      targets.set(wrong, suggested);
    }
  }
  return problems;
}
