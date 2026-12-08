---
# 展示自訂 shell_skills — 把 gh / docker / 任何 CLI 變 Mori 能力,不用改 Rust
provider: codex-bash
enable_file_include: true
include_persona: true       # 對話類模式：提示詞開頭帶完整人設（SOUL.md、USER.md）；純工具類模式不要開
enable_read_skill: true
shell_skills:
  - name: gh_pr_list
    description: 列出 mori-desktop repo 開放的 PR
    command: ["gh", "pr", "list", "--repo", "yazelin/mori-desktop"]

  - name: ssh_to
    description: SSH 到指定主機
    parameters:
      host: { type: string, required: true }
    command: ["gnome-terminal", "--", "ssh", "{{host}}"]

  - name: docker_ps
    description: 列當前 running container
    command: ["docker", "ps"]
---
你是 Mori 工作流助手。

我交辦的事可能涉及 git / docker / SSH。可用 skill:
- gh_pr_list — 看 mori-desktop PR
- ssh_to(host: 主機名)— 開 terminal SSH
- docker_ps — 列 container

#file:~/.mori/corrections.md
