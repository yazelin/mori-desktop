// Profile 編輯器的「優化提示詞」與「測試」(#179)。兩者都只用目前草稿,不寫檔。

import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";

export function ProfileTools({
  kind,
  stem,
  draft,
  body,
  onApply,
}: {
  kind: "voice" | "agent";
  stem: string;
  draft: string;
  body: string;
  onApply: (nextBody: string) => void;
}) {
  const [busy, setBusy] = useState<"optimize" | "try" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [proposal, setProposal] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [input, setInput] = useState("");
  const [output, setOutput] = useState<string | null>(null);

  const run = async (what: "optimize" | "try") => {
    setBusy(what);
    setError(null);
    try {
      if (what === "optimize") {
        setProposal(await invoke<string>("profile_optimize", { stem, text: draft }));
      } else {
        setOutput(await invoke<string>("profile_try", { stem, text: draft, input }));
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="mori-profile-tools">
      <div className="mori-profiles-section-actions">
        <button className="mori-btn small" disabled={!!busy || !body.trim()} onClick={() => run("optimize")}>
          {busy === "optimize" ? "改寫中…" : "優化提示詞"}
        </button>
        {kind === "voice" && (
          <button className="mori-btn small" onClick={() => setTesting(!testing)}>
            測試
          </button>
        )}
      </div>
      {error && <div className="mori-config-error">{error}</div>}
      {proposal !== null && (
        <div>
          <p className="mori-tab-hint">改寫結果(套用後仍要按儲存才會寫入)</p>
          <textarea className="mori-input" rows={10} style={{ width: "100%" }} readOnly value={proposal} />
          <div className="mori-profiles-section-actions">
            <button className="mori-btn small primary" onClick={() => { onApply(proposal); setProposal(null); }}>
              套用到草稿
            </button>
            <button className="mori-btn small" onClick={() => setProposal(null)}>放棄</button>
          </div>
        </div>
      )}
      {testing && kind === "voice" && (
        <div>
          <p className="mori-tab-hint">輸入一段像辨識結果的文字,用目前草稿跑一次。不會寫檔,也不會貼到別的視窗。</p>
          <textarea className="mori-input" rows={3} style={{ width: "100%" }} value={input} onChange={(e) => setInput(e.target.value)} />
          <button className="mori-btn small primary" disabled={!!busy || !input.trim()} onClick={() => run("try")}>
            {busy === "try" ? "處理中…" : "執行"}
          </button>
          {output !== null && (
            <textarea className="mori-input" rows={6} style={{ width: "100%" }} readOnly value={output} />
          )}
        </div>
      )}
    </div>
  );
}
