export const title = "必須テスト2本が完了判定に届くまで";
export const colors = { 読み取り: "blue", 判定: "teal", 保留: "tan", 欠落: "orange" };
const retained = v => v.loaded.length + v.skipped.length;
export function state(v) {
  switch (v.phase) {
    case "read":
      if (v.todo.length === 2) return "必須2本を指定";
      if (v.todo.length === 1) return "1本目を処理";
      if (!retained(v)) return "2本とも記録なし";
      // Fall through: registering the suite does not change which IDs survived.
    case "verify":
      return retained(v) === 2 ? "2本の記録で判定" : "1本だけで判定";
    case "fallback": return "別の検査を作成";
    case "ready": return v.passed.length === 2 ? "必須2本が合格" : "欠落を見逃して承認";
    case "complete": return v.passed.length === 2 ? "完了" : "誤完了";
    case "held": return "完了を見送り";
  }
}
export function group(v) {
  if (v.phase === "held") return "保留";
  if (v.phase === "read" && v.todo.length > 0) return "読み取り";
  if (retained(v) < 2) return "欠落";
  return "判定";
}
export function step(action, from, to) {
  if (from.phase === "read" && to.phase === "read") {
    if (!to.todo.length && retained(to) === 1) return "片方を記録せず";
    if (action === "Unreadable" && to.skipped.length === from.skipped.length)
      return "欠落か空で記録せず";
    return "識別子を記録";
  }
  switch (action) {
    case "Fallback": return "既存の検査が残らない";
    case "AlternativeGate": return "別の検査で承認";
    case "Assess": return to.phase === "held" ? "不合格か確認不足" : "登録分が合格";
    case "ReturnComplete": return "反映に成功";
    case "Stop": return "中断";
    case "Existing": return "検査対象を確定";
    case "Pass": return "合格を受領";
    case "FailOrUnknown": return "不合格か判定不能";
    case "Done": return "終了";
  }
}
