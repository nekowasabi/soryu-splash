# AFBR の結果報告

直接比較していない指標の改善を主張しない。

| 報告の判断 | 判定する実装 | 回帰テスト |
|---|---|---|
| 再検査と終了記録の欠落を含む母数 | `report.candidate_stops` | `test_report.py` の `test_candidate_ids_take_precedence_over_budget_and_rechecks` |
| 選別方式を比較できる試行 | `candidate_report.compare_selections` | `test_candidate_report.py` の `test_selection_counts_both_directions_and_all_wrong` |
| 未知課題の解決率と反証の信頼性を分けて報告 | `practical_report.summarize_regression` | `test_practical_report.py` |
