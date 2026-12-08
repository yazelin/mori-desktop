# 即時（streaming）辨識評估（#184）

日期：2026-12-08。供應商資料以當天官方文件為準，價格與型號變動很快，實作前要再查一次。沒有寫任何原型，以下的工作量是估計。

## 結論

**現在不做。** 預設的 Groq 路徑在文件上沒有即時介面，要做就得多接一家供應商；而預設的整理流程要等整段講完才能跑，即時出字只在關掉整理時看得出差別。

先做兩件便宜的事：量出目前「停止錄音到貼上」各段花多少時間（辨識、整理、貼上），確認等待感到底來自哪一段；長錄音的辨識若是瓶頸，再回頭評估。

## 供應商

| 供應商 | 即時介面 | 費用（每分鐘音訊） | 備註 |
|---|---|---|---|
| Groq（目前預設） | 文件只列檔案上傳端點，**沒有查到**即時介面 | whisper-large-v3-turbo $0.04／小時，每次最少計 10 秒 | [speech-to-text](https://console.groq.com/docs/speech-to-text) |
| OpenAI | WebSocket（`/v1/realtime?intent=transcription`），另有 WebRTC | 即時轉錄約 $0.017；非即時 `gpt-4o-mini-transcribe` 約 $0.003 | 可指定 `zh-tw`；音訊為 24 kHz PCM16。[guide](https://developers.openai.com/api/docs/guides/realtime-transcription)、[pricing](https://developers.openai.com/api/docs/pricing) |
| Gemini | Live API（WebSocket） | `gemini-3.5-transcribe-live` 估約 $0.009；有免費層 | 音訊 16 kHz PCM；語言表含繁體中文；**免費層資料會用於改善產品**。[capabilities](https://aistudio.google.com/docs/live-api/capabilities)、[pricing](https://aistudio.google.com/docs/pricing) |

中文實際準確度三家都沒有測。

## 與整理（cleanup）怎麼搭

- `cleanup_level: smart`（預設）：整理需要完整句子。維持「講完一次整理、一次貼上」，即時結果只拿來在浮動視窗預覽，不貼進使用者的應用程式。
- `none`／`minimal`：可以逐段貼。但已貼出的字收不回來，只能貼供應商標記為完成的段落，不能貼中間的暫定結果。

## 斷句與靜音偵測

不開放給使用者調。用供應商預設值；真的有人遇到斷句問題再開。

## 失敗時

錄音照現在的方式完整留在本機。即時連線失敗或中斷就改走現有的整段上傳，使用者只會覺得慢一點。**只在尚未貼出任何字時**可以這樣退回，否則會重複。

## 若要做，工作量

| 階段 | 內容 | 估計 |
|---|---|---|
| 1 | 錄音執行緒邊錄邊送、一家供應商的 WebSocket、浮動視窗預覽、失敗退回 | 5～8 天 |
| 2 | `none`／`minimal` 的逐段貼上（三個平台的貼上時機與剪貼簿還原） | 3～5 天 |
| 3 | 第二家供應商 | 2～3 天 |
