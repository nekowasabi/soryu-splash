export const title = { lemmas: "旧規則の反例と現行の規則の保証", proof: "どの命題が証明できたか" };
const descriptions = {
  one_missing: "旧規則では1本欠落しても残りが合格すれば承認される",
  both_missing: "旧規則では全て欠落しても別の検査で承認される",
  names_preserved: "現行の規則は必須テストの識別子を全て残す",
  all_pass: "全記録の合格と全必須テストの合格が一致する",
  exact_admission: "必須テストがあれば全て合格したときだけ承認する",
  audit: "旧規則の誤完了と現行の規則の成立条件を確認する"
};
export const lemma = info => descriptions[info.name.split(".").at(-1)];
export const group = () => "必須テストの確認";
const claims = {
  root: "旧規則の反例と現行の規則を確認",
  "root.0": "1本の欠落を見逃す",
  "root.1": "全件欠落と修正後の条件を確認",
  "root.1.0": "別の検査だけで承認する",
  "root.1.1": "必須が1本以上なら全件合格のときだけ承認する",
};
export const branch = info => claims[info.id];
export const caseLabel = (tag, info) => ({
  "root.0": "旧規則の一部欠落",
  "root.1": "残りの検証",
  "root.1.0": "旧規則の全件欠落",
  "root.1.1": "現行の規則",
})[info.id];
