export const title = { lemmas: "助言と公式成績", proof: "公式成績が保たれる理由" };
const labels = {
  record_preserves: "助言を1件記録しても成績は同じ",
  history_preserves: "何件記録しても元の成績は同じ",
  advice_is_only_advice: "助言の内容と件数によらず公式成績を表示",
};
export const lemma = info => labels[info.name.split(".").at(-1)];
