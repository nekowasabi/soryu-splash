export const title = { lemmas: "検証必須の最終回答", proof: "すべての入力を扱う場合分け" };
const labels = {
  feature_map: "すべての最終回答が機能マップと一致する",
  missing_record: "記録なし：再確認が2回未満なら再確認、以降は未検証で返す",
  complete_iff_current: "検証記録と現在のツリーが一致する場合だけ完了する",
  changed_tree: "記録が古い：再確認が2回未満なら再確認、以降は未検証で返す",
};
export const lemma = info => labels[info.shortName];
